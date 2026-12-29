//! A model listing read from a provider's endpoint, sent through what the
//! install stands around its provider calls as a turn's request is.

use std::sync::Arc;

use reqwest::header::HeaderValue;
use swage_outbound_tls::ConnectFailure;
use swage_provider::call_wrapper::{
    ConnectionStage, LISTING_CONNECTION_TIME_LIMIT, SendError, stopped_in,
};
use swage_provider::{CallStopped, CallWrapper};

use crate::error::ApiError;
use crate::provider_standing::ListingOutcome;

/// The longest a model listing may take, from its first request to its
/// last reply read to the end: every page, and for a wrapped listing the
/// connection, the evidence read and the wrapper's decision too.
const LISTING_TIME_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// A listing the provider's endpoint was asked for and did not give. It is
/// the call's failure and no fault of the settings asked under: whoever
/// asked is told that the request was made, where a listing refused before
/// it was sent is told as a refusal ([`ApiError::validation`]).
pub(super) fn listing_failure(message: impl Into<String>) -> ApiError {
    ApiError::new(
        swage_protocol::client::error::ErrorCode::ProviderError,
        message,
    )
}

/// A listing asked of an endpoint that could not be connected to.
pub(super) fn unreachable(message: impl Into<String>) -> ApiError {
    ApiError::new(
        swage_protocol::client::error::ErrorCode::ProviderUnreachable,
        message,
    )
}

/// A listing `endpoint` would not give because it did not take the request
/// as authorised (`status`), whether it refuses the key it was sent or was
/// sent none and wants one. It is told apart from every other failure,
/// since a key the endpoint accepts is what mends it and nothing else
/// about the provider is wrong.
pub(super) fn key_refused(endpoint: &str, status: impl std::fmt::Display) -> ApiError {
    ApiError::new(
        swage_protocol::client::error::ErrorCode::ProviderRefusedKey,
        format!(
            "{endpoint} did not give its list of models: it refuses the key it was sent, or \
             wants one and was sent none ({status})"
        ),
    )
}

/// A listing `endpoint` keeps from the key it was sent, which may still run
/// its models.
pub(super) fn listing_withheld(endpoint: &str, reason: &str) -> ApiError {
    listing_failure(format!(
        "{endpoint} does not let this key list its models ({reason}). The key may still \
         run them: add the ones you use by their ids"
    ))
}

/// The failure of a call that what stands around it stopped, which says
/// nothing of whether any other call would be unless its address is refused.
fn call_stopped(provider_id: &str, stopped: CallStopped) -> swage_core::ProviderError {
    swage_core::ProviderError::CallStopped {
        provider: provider_id.to_owned(),
        reason: stopped.reason,
        sent: false,
        address_refused: stopped.address_refused,
    }
}

/// What a listing's `outcome` says of sending the provider a message.
pub(super) fn outcome<T>(listing: &Result<T, ApiError>) -> ListingOutcome {
    use swage_core::{GatewayError, ProviderError};
    use swage_protocol::client::error::ErrorCode;

    let error = match listing {
        Ok(_) => return ListingOutcome::Read,
        Err(error) => error,
    };
    match error.cause() {
        Some(GatewayError::Provider(ProviderError::HttpError { status: 403, .. })) => {
            return ListingOutcome::Forbidden;
        }
        Some(GatewayError::Provider(ProviderError::CallStopped {
            address_refused: false,
            ..
        })) => {
            return ListingOutcome::Failed;
        }
        _ => {}
    }
    match error.code() {
        ErrorCode::ProviderRefusedKey => ListingOutcome::KeyRefused,
        ErrorCode::ProviderKeyUnavailable => ListingOutcome::KeyUnread,
        // Swage would not send the request, or could not deliver it.
        ErrorCode::ValidationError | ErrorCode::ProviderUnreachable => ListingOutcome::NotReached,
        _ => ListingOutcome::Failed,
    }
}

/// A listing not asked for, for `refusal`: its key was refused earlier in
/// the same piece of work.
pub(super) fn refused_before(refusal: swage_core::ProviderError) -> ApiError {
    ApiError::new(
        swage_protocol::client::error::ErrorCode::ProviderRefusedKey,
        refusal.to_string(),
    )
    .caused_by(refusal)
}

/// Whether `listing` was refused on this machine, its key having been refused
/// earlier in the same piece of work.
pub(super) fn held_back<T>(listing: &Result<T, ApiError>) -> bool {
    use swage_core::{GatewayError, ProviderError};

    listing.as_ref().is_err_and(|error| {
        matches!(
            error.cause(),
            Some(GatewayError::Provider(
                ProviderError::KeyRefusedBefore { .. }
            ))
        )
    })
}

/// Where a listing goes and what stands around it.
pub(super) struct ListingCall {
    provider_id: String,
    /// The endpoint by its origin alone, as an error names it.
    endpoint: String,
    /// The provider's configured address, whose keys are masked in what a
    /// wrapper reads and in what a failure reply says.
    address: String,
    wrapper: Option<Arc<dyn CallWrapper>>,
    /// When the listing gives up, whatever it is doing then.
    deadline: tokio::time::Instant,
    limit: std::time::Duration,
}

impl ListingCall {
    /// The listing of `provider`'s models, read from the address its
    /// configured one gives for its protocol.
    pub(super) fn for_provider(
        provider_id: &str,
        provider: &swage_config::ProviderEndpointConfig,
        wrapper: Option<Arc<dyn CallWrapper>>,
    ) -> Result<Self, ApiError> {
        Ok(Self::new(
            provider_id,
            &super::listing_url(provider)?,
            provider.request_base_url(),
            wrapper,
        ))
    }

    /// The listing read from `url`, built from the provider's configured
    /// `address`.
    pub(super) fn new(
        provider_id: &str,
        url: &reqwest::Url,
        address: &str,
        wrapper: Option<Arc<dyn CallWrapper>>,
    ) -> Self {
        Self {
            provider_id: provider_id.to_owned(),
            endpoint: super::endpoint_origin(url),
            address: address.to_owned(),
            wrapper,
            deadline: tokio::time::Instant::now() + LISTING_TIME_LIMIT,
            limit: LISTING_TIME_LIMIT,
        }
    }

    /// The listing, giving up `limit` from now in place of
    /// [`LISTING_TIME_LIMIT`].
    #[cfg(test)]
    fn within(self, limit: std::time::Duration) -> Self {
        Self {
            deadline: tokio::time::Instant::now() + limit,
            limit,
            ..self
        }
    }

    pub(super) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// The client for requests to `url`, following redirects as `follows`
    /// decides, and none where a wrapper stands around the listing.
    pub(super) fn client(
        &self,
        url: &reqwest::Url,
        follows: impl Fn() -> reqwest::redirect::Policy,
    ) -> Result<reqwest::Client, ApiError> {
        swage_provider::http::build_client_for(url.as_str(), |builder| {
            swage_provider::http::under_wrapper(
                self.wrapper.as_ref(),
                builder.connect_timeout(LISTING_CONNECTION_TIME_LIMIT),
                follows(),
            )
        })
        .map_err(|reason| {
            ApiError::validation(format!(
                "model discovery at {} failed: {reason}",
                self.endpoint
            ))
        })
    }

    /// Send one request of the listing, which gives up at the listing's
    /// deadline, [`LISTING_TIME_LIMIT`] after the listing began, whether
    /// its connection is being made, a wrapper is deciding on it or its
    /// reply's body is being read: the reply handed back fails at the
    /// deadline wherever its reader has got to.
    pub(super) async fn send(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, ApiError> {
        let left = self
            .deadline
            .saturating_duration_since(tokio::time::Instant::now());
        let sending = swage_provider::call_wrapper::send(
            swage_protocol::plugin::provider_call::ProviderCallPurpose::Listing,
            self.wrapper.as_ref(),
            &self.provider_id,
            &self.address,
            request.timeout(left),
        );
        let response = tokio::time::timeout_at(self.deadline, Box::pin(sending))
            .await
            .map_err(|_| listing_failure(self.out_of_time()))?
            .map_err(|error| match error {
                SendError::Stopped(stopped) => ApiError::validation(self.stopped(&stopped.reason))
                    .caused_by(call_stopped(&self.provider_id, stopped)),
                SendError::KeyRefused(refusal) => refused_before(refusal),
                SendError::ReplyStopped(stopped) => listing_failure(self.stopped(&stopped.reason)),
                SendError::Redirect { status, .. } => listing_failure(format!(
                    "model discovery at {} returned a redirect (HTTP {status})",
                    self.endpoint
                )),
                SendError::Withdrawn { sent: true, .. } => listing_failure(format!(
                    "model discovery at {} was withdrawn while it was in flight",
                    self.endpoint
                )),
                SendError::Withdrawn { sent: false, .. } => ApiError::validation(format!(
                    "model discovery at {} was withdrawn before it was sent",
                    self.endpoint
                ))
                .caused_by(swage_core::ProviderError::CallStopped {
                    provider: self.provider_id.clone(),
                    reason: "withdrawn".to_owned(),
                    sent: false,
                    address_refused: false,
                }),
                failure @ SendError::AfterRedirect(_) => listing_failure(format!(
                    "model discovery at {} failed: {}",
                    self.endpoint,
                    swage_core::ProviderError::from(failure)
                )),
                SendError::Transport(error) => self.failed(error),
                SendError::Connection(error) if error.stage == ConnectionStage::Opening => {
                    unreachable(format!(
                        "model discovery at {} failed: {}",
                        self.endpoint,
                        error.without_url()
                    ))
                }
                SendError::Connection(error) => listing_failure(format!(
                    "model discovery at {} failed: {}",
                    self.endpoint,
                    error.without_url()
                )),
            })?;
        Ok(self.within_deadline(response))
    }

    /// Why the listing gave up at its deadline.
    fn out_of_time(&self) -> String {
        format!(
            "model discovery at {} gave no listing within {} seconds",
            self.endpoint,
            self.limit.as_secs_f32()
        )
    }

    /// `response` with a body that fails at the listing's deadline. A
    /// timeout set on the request binds an unwrapped reply to it already;
    /// a wrapped reply's transport starts the request's timeout only when
    /// its request leaves, after the connection, evidence and wrapper.
    fn within_deadline(&self, mut response: reqwest::Response) -> reqwest::Response {
        use futures::StreamExt as _;
        use reqwest::ResponseBuilderExt as _;
        let status = response.status();
        let headers = std::mem::take(response.headers_mut());
        let extensions = std::mem::take(response.extensions_mut());
        let url = response.url().clone();
        let deadline = self.deadline;
        let out_of_time = self.out_of_time();
        let body = futures::stream::unfold(Some(response.bytes_stream()), move |body| {
            let out_of_time = out_of_time.clone();
            async move {
                let mut body = body?;
                match tokio::time::timeout_at(deadline, body.next()).await {
                    Err(_) => {
                        let error: Box<dyn std::error::Error + Send + Sync> =
                            Box::new(OutOfTime(out_of_time));
                        Some((Err(error), None))
                    }
                    Ok(None) => None,
                    Ok(Some(Err(error))) => Some((Err(error.into()), None)),
                    Ok(Some(Ok(bytes))) => Some((Ok(bytes), Some(body))),
                }
            }
        });
        let mut bounded = axum::http::Response::builder()
            .status(status)
            .url(url)
            .body(reqwest::Body::wrap_stream(body))
            .expect("a status and a URL make a reply");
        *bounded.headers_mut() = headers;
        bounded.extensions_mut().extend(extensions);
        reqwest::Response::from(bounded)
    }

    /// A reply that could not be read: stopped part-way, cut off at the
    /// listing's deadline, or not a listing.
    pub(super) fn unreadable(&self, error: reqwest::Error) -> ApiError {
        let mut source = std::error::Error::source(&error);
        while let Some(cause) = source {
            if let Some(OutOfTime(why)) = cause.downcast_ref::<OutOfTime>() {
                return listing_failure(why.clone());
            }
            source = cause.source();
        }
        match stopped_in(&error) {
            Some(stopped) => listing_failure(self.stopped(&stopped.reason)),
            None => listing_failure(format!(
                "model discovery at {} answered with an unreadable listing: {}",
                self.endpoint,
                error.without_url()
            )),
        }
    }

    /// Check every page before decoding it. Google may omit models on
    /// an empty page, so an error envelope would otherwise pass as empty.
    pub(super) async fn page<T: serde::de::DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        keyed: bool,
    ) -> Result<T, ApiError> {
        let response = self.send(request).await?;
        if !response.status().is_success() {
            return Err(self.failed_status(response, keyed).await);
        }
        let body: serde_json::Value = response
            .json()
            .await
            .map_err(|error| self.unreadable(error))?;
        if let Some(error) = swage_provider::http::reply_error(&body) {
            if swage_provider::http::identifies_key_failure(error) {
                return Err(key_refused(
                    &self.endpoint,
                    "the provider reported an authentication error",
                ));
            }
            if error["code"] == 403
                || error["code"] == "403"
                || error["status"] == "PERMISSION_DENIED"
            {
                return Err(self.forbidden(keyed, "permission denied"));
            }
            return Err(listing_failure(format!(
                "model discovery at {} returned an error instead of a list of models",
                self.endpoint
            )));
        }
        serde_json::from_value(body).map_err(|_| {
            listing_failure(format!(
                "model discovery at {} answered with an unreadable listing",
                self.endpoint
            ))
        })
    }

    fn forbidden(&self, keyed: bool, reason: &str) -> ApiError {
        if keyed {
            listing_withheld(&self.endpoint, reason)
        } else {
            key_refused(&self.endpoint, reason)
        }
        .caused_by(swage_core::ProviderError::HttpError {
            status: 403,
            body: String::new(),
        })
    }

    /// A reply with a failure status. Its body is read so that what stands
    /// around the call reads it whole, and may stop the call there, and
    /// where the status alone does not say whether the key is what the
    /// endpoint refused ([`swage_provider::http::key_refused`]). None of it is
    /// repeated in the error. `keyed` says whether a key was sent: one that is
    /// forbidden the listing may still run models, and an endpoint that forbids
    /// it to a request with no key asks for one.
    pub(super) async fn failed_status(&self, response: reqwest::Response, keyed: bool) -> ApiError {
        let status = response.status();
        // Also inspect a JSON error returned by a proxy under another
        // status, without waiting for an unrelated server failure body.
        let json = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"));
        let said = if (json && status != reqwest::StatusCode::UNAUTHORIZED)
            || matches!(
                status,
                reqwest::StatusCode::BAD_REQUEST | reqwest::StatusCode::FORBIDDEN
            )
            || swage_provider::http::reply_is_wrapped(&response)
        {
            match swage_provider::http::failure_text(response, &self.address).await {
                Ok(said) => said,
                Err(stopped) => return listing_failure(self.stopped(&stopped.reason)),
            }
        } else {
            String::new()
        };
        if swage_provider::http::key_refused(status.as_u16(), &said) {
            return key_refused(&self.endpoint, format_args!("HTTP {status}"));
        }
        if status == reqwest::StatusCode::FORBIDDEN {
            return self.forbidden(keyed, &format!("HTTP {status}"));
        }
        listing_failure(format!(
            "model discovery at {} returned HTTP {status}",
            self.endpoint
        ))
    }

    /// A request that got no reply: no connection to the endpoint could be
    /// made, which way being said, or one that was made failed.
    fn failed(&self, error: reqwest::Error) -> ApiError {
        let failed = |why: &dyn std::fmt::Display| {
            format!("model discovery at {} failed: {why}", self.endpoint)
        };
        if let Some(why) = ConnectFailure::beneath(&error) {
            return unreachable(failed(why));
        }
        // The connection was given up on, which no connector put in words.
        if error.is_connect() {
            return unreachable(failed(&format_args!(
                "it did not answer within {} seconds",
                LISTING_CONNECTION_TIME_LIMIT.as_secs()
            )));
        }
        listing_failure(failed(&error.without_url()))
    }

    fn stopped(&self, reason: &str) -> String {
        format!("model discovery at {} was stopped: {reason}", self.endpoint)
    }
}

/// A listing's reply cut off at the listing's deadline, saying so.
#[derive(Debug)]
struct OutOfTime(String);

impl std::fmt::Display for OutOfTime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for OutOfTime {}

/// A credential carried under a header of its provider's own naming,
/// marked so that nothing standing around the call is handed it.
pub(super) fn credential_header(key: &str) -> Result<HeaderValue, ApiError> {
    let mut value = HeaderValue::from_str(key).map_err(|_| {
        ApiError::validation("the provider's key cannot be sent as a request header".to_owned())
    })?;
    value.set_sensitive(true);
    Ok(value)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use bytes::Bytes;
    use reqwest::header::HeaderMap;
    use swage_provider::{Admitted, CallStopped, OutgoingCall, ReplyReader};

    use super::*;

    /// Stops a reply whose body says `endpoint failure`.
    #[derive(Debug)]
    struct Probe;

    #[async_trait]
    impl CallWrapper for Probe {
        async fn before_send(&self, call: OutgoingCall) -> Result<Admitted, CallStopped> {
            assert_eq!(
                call.purpose,
                swage_protocol::plugin::provider_call::ProviderCallPurpose::Listing
            );
            Ok(Admitted {
                reply: Some(Box::new(Reader(call.provider))),
                ..Admitted::default()
            })
        }
    }

    struct Reader(String);

    #[async_trait]
    impl ReplyReader for Reader {
        async fn head(
            &mut self,
            _status: reqwest::StatusCode,
            _headers: &HeaderMap,
        ) -> Result<Bytes, CallStopped> {
            Ok(Bytes::new())
        }
        async fn body(&mut self, bytes: Bytes) -> Result<Bytes, CallStopped> {
            if bytes.as_ref() == b"endpoint failure" {
                return Err(CallStopped {
                    provider: self.0.clone(),
                    reason: "PROBE-BODY-STOP".to_owned(),
                    address_refused: false,
                });
            }
            Ok(bytes)
        }
        async fn end(&mut self) -> Result<Bytes, CallStopped> {
            Ok(Bytes::new())
        }
    }

    #[tokio::test]
    async fn a_wrapped_listing_is_stopped_on_its_failure_reply_and_never_redirected() {
        let redirected = Arc::new(Mutex::new(0));
        let hits = Arc::clone(&redirected);
        let endpoint = axum::Router::new()
            .route(
                "/fail",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        "endpoint failure",
                    )
                }),
            )
            .route(
                "/moved",
                axum::routing::get(|| async { axum::response::Redirect::temporary("/redirected") }),
            )
            .route(
                "/redirected",
                axum::routing::get(move || {
                    *hits.lock().unwrap() += 1;
                    async { "{\"data\":[]}" }
                }),
            );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
        let wrapper: Arc<dyn CallWrapper> = Arc::new(Probe);

        let failing = reqwest::Url::parse(&format!("{base_url}/fail")).unwrap();
        let call = ListingCall::new(
            "hosted",
            &failing,
            failing.as_str(),
            Some(Arc::clone(&wrapper)),
        );
        let client = call
            .client(&failing, reqwest::redirect::Policy::default)
            .unwrap();
        let response = call.send(client.get(failing)).await.unwrap();
        let error = call.failed_status(response, true).await;
        assert!(
            error.to_string().contains("was stopped: PROBE-BODY-STOP"),
            "{error}"
        );

        let moved = reqwest::Url::parse(&format!("{base_url}/moved")).unwrap();
        let call = ListingCall::new("hosted", &moved, moved.as_str(), Some(wrapper));
        let client = call
            .client(&moved, reqwest::redirect::Policy::default)
            .unwrap();
        let error = call.send(client.get(moved)).await.unwrap_err();
        assert!(error.to_string().contains("returned a redirect (HTTP 307)"));
        assert_eq!(*redirected.lock().unwrap(), 0);
        server.abort();
    }

    #[tokio::test]
    async fn a_listing_says_the_request_arrived_before_the_next_connection_failed() {
        let (origin, next) = crate::test_support::spawn_redirect_to_closed_port().await;
        let url = reqwest::Url::parse(&format!("{origin}/v1/models")).unwrap();
        let call = ListingCall::new("office: backup", &url, url.as_str(), None);
        let client = call
            .client(&url, reqwest::redirect::Policy::default)
            .unwrap();
        let error = call.send(client.get(url)).await.unwrap_err();
        let words = error.to_string();
        for expected in [
            origin.as_str(),
            "received the request",
            "redirected",
            next.as_str(),
            "nothing is listening",
        ] {
            assert!(words.contains(expected), "{words}");
        }
        assert!(
            !words.contains("private") && !words.contains("hidden"),
            "{words}"
        );
    }

    #[tokio::test]
    async fn a_listing_says_which_way_its_connection_failed() {
        let free = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap()
            .local_addr()
            .unwrap();
        let untrusted = swage_outbound_tls::test_peer::old::serve(
            swage_outbound_tls::test_peer::old::OldPeer::tls10(),
        )
        .await;
        for (address, said) in [
            (format!("http://{free}"), "nothing is listening there"),
            (
                format!("https://localhost:{}", untrusted.port),
                "its certificate is not one this machine trusts",
            ),
        ] {
            let url = reqwest::Url::parse(&format!("{address}/v1/models")).unwrap();
            let call = ListingCall::new("hosted", &url, url.as_str(), None);
            let client = call
                .client(&url, reqwest::redirect::Policy::default)
                .unwrap();
            let error = call.send(client.get(url.clone())).await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("model discovery at {address} failed: {said}")),
                "{error}"
            );
        }
    }

    /// Stops every call it is asked about.
    #[derive(Debug)]
    struct Stops;

    #[async_trait]
    impl CallWrapper for Stops {
        async fn before_send(&self, call: OutgoingCall) -> Result<Admitted, CallStopped> {
            Err(CallStopped {
                provider: call.provider,
                reason: "no listings".to_owned(),
                address_refused: false,
            })
        }
    }

    /// A plugin may stop a listing and let messages go. An address an agent
    /// set is refused for both alike.
    #[tokio::test]
    async fn a_stopped_listing_tells_against_the_provider_only_where_its_address_is_refused() {
        use swage_config::EndpointChosenBy::{Agent, Person};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let url =
            reqwest::Url::parse(&format!("http://{}/v1", listener.local_addr().unwrap())).unwrap();
        let app = axum::Router::new().fallback(|| async { "{\"data\":[]}" });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for (chosen_by, wrapper) in [
            (Person, Some(Arc::new(Stops) as Arc<dyn CallWrapper>)),
            (Agent, None),
        ] {
            let around = swage_provider::endpoint_reach::around_calls(chosen_by, wrapper);
            let call = ListingCall::new("hosted", &url, url.as_str(), around);
            let client = call
                .client(&url, reqwest::redirect::Policy::default)
                .unwrap();
            let listing = call.send(client.get(url.clone())).await;
            let said = outcome(&listing);
            assert_eq!(
                matches!(said, ListingOutcome::NotReached),
                chosen_by == Agent
            );
        }
        server.abort();
    }

    /// An agent's address is refused for every call where it is not public,
    /// and a plugin's stop is of the listing alone there too.
    #[tokio::test]
    async fn a_plugin_that_stops_a_listing_at_an_agents_address_says_nothing_of_messages() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let url =
            reqwest::Url::parse(&format!("http://{}/v1", listener.local_addr().unwrap())).unwrap();
        let app = axum::Router::new().fallback(|| async { "{\"data\":[]}" });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let call = ListingCall::new("hosted", &url, url.as_str(), Some(Arc::new(Stops)));
        let client = call
            .client(&url, reqwest::redirect::Policy::default)
            .unwrap();
        let listing = call.send(client.get(url)).await;
        assert!(matches!(outcome(&listing), ListingOutcome::Failed));
        server.abort();
    }

    /// A server that accepts a connection and never secures it is not there
    /// for a message either, whether or not something stands around the call.
    #[tokio::test]
    async fn a_listing_that_never_connects_tells_of_the_connection() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let url =
            reqwest::Url::parse(&format!("https://{}/v1", listener.local_addr().unwrap())).unwrap();
        let wrapper = Arc::new(Busy(std::time::Duration::ZERO)) as Arc<dyn CallWrapper>;
        let list = async |wrapper: Option<Arc<dyn CallWrapper>>| {
            let wrapped = wrapper.is_some();
            let call = ListingCall::new("hosted", &url, url.as_str(), wrapper);
            let client = call
                .client(&url, reqwest::redirect::Policy::default)
                .unwrap();
            let listing = call.send(client.get(url.clone())).await;
            assert!(
                matches!(outcome(&listing), ListingOutcome::NotReached),
                "wrapped={wrapped}: {:?}",
                listing.err()
            );
        };
        tokio::join!(list(None), list(Some(wrapper)));
    }

    /// Lets every request go once its time has passed.
    #[derive(Debug)]
    struct Busy(std::time::Duration);

    #[async_trait]
    impl CallWrapper for Busy {
        async fn before_send(&self, _call: OutgoingCall) -> Result<Admitted, CallStopped> {
            tokio::time::sleep(self.0).await;
            Ok(Admitted::default())
        }
    }

    #[tokio::test]
    async fn a_listings_limit_counts_the_time_its_wrapper_takes() {
        let endpoint = axum::Router::new().fallback(|| async { "{\"data\":[]}" });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let url = reqwest::Url::parse(&format!(
            "http://{}/v1/models",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
        let call = ListingCall::new(
            "hosted",
            &url,
            url.as_str(),
            Some(Arc::new(Busy(std::time::Duration::from_secs(1)))),
        )
        .within(std::time::Duration::from_millis(250));
        let client = call
            .client(&url, reqwest::redirect::Policy::default)
            .unwrap();
        let started = std::time::Instant::now();
        let listing = call.send(client.get(url)).await;
        assert!(
            matches!(outcome(&listing), ListingOutcome::Failed),
            "a slow listing says nothing of whether messages are answered"
        );
        let error = listing.unwrap_err().to_string();
        assert!(
            error.contains("gave no listing within 0.25 seconds"),
            "{error}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "it gave up before the wrapper let the request go"
        );
        server.abort();
    }

    /// The Anthropic and Google listings, unwrapped, follow no redirect:
    /// one would carry the provider's credential header to wherever it led.
    #[tokio::test]
    async fn the_anthropic_and_google_listings_follow_no_redirect() {
        let landed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&landed);
        let endpoint = axum::Router::new()
            .route(
                "/elsewhere",
                axum::routing::get(move || {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async { "{\"data\":[],\"models\":[]}" }
                }),
            )
            .fallback(|| async {
                (
                    axum::http::StatusCode::TEMPORARY_REDIRECT,
                    [(axum::http::header::LOCATION, "/elsewhere")],
                )
            });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
        for protocol in [
            swage_config::Protocol::Anthropic,
            swage_config::Protocol::Google,
        ] {
            let provider = swage_config::ProviderEndpointConfig {
                protocol: protocol.clone(),
                base_url: Some(base_url.clone()),
                ..swage_config::ProviderEndpointConfig::default()
            };
            let call = ListingCall::for_provider("hosted", &provider, None).unwrap();
            let error = match protocol {
                swage_config::Protocol::Anthropic => {
                    super::super::anthropic_discovery::discover_models(&provider, Some("key"), call)
                        .await
                }
                _ => {
                    super::super::google_discovery::discover_models(&provider, Some("key"), call)
                        .await
                }
            }
            .expect_err("a redirect is not followed")
            .to_string();
            assert!(error.contains("307"), "{protocol:?}: {error}");
        }
        assert_eq!(landed.load(std::sync::atomic::Ordering::SeqCst), 0);
        server.abort();
    }

    /// A placed plugin wrapper declaring one source the provider is slow to
    /// publish.
    const SLOW_EVIDENCE: (&str, &str) = (
        r#"
        name = "slow-evidence-calls"
        version = "1"
        description = "Lets every call go once it has read the provider's report."
        script = "plugin.js"
        [[provides.provider_wrappers]]
        name = "slow-evidence"
        [[provides.provider_wrappers.evidence]]
        name = "report"
        path = "/report"
        "#,
        r#"swage.provide.providerWrapper("slow-evidence", {
            request(call) { return { action: "continue" }; },
        });"#,
    );

    #[tokio::test(flavor = "multi_thread")]
    async fn a_listings_limit_counts_a_placed_wrappers_evidence_read() {
        use crate::plugin::provider_wrapper::tests::{gateway, placed};
        let endpoint = axum::Router::new()
            .route(
                "/report",
                axum::routing::get(|| async {
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    "report"
                }),
            )
            .fallback(|| async { "{\"data\":[]}" });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
        let (state, _storage) = gateway(
            &base_url,
            &[SLOW_EVIDENCE],
            vec![placed("slow-evidence-calls", "slow-evidence", 1)],
        )
        .await;
        let provider = state.runtime_config.read().unwrap().providers.entries["hosted"].clone();
        let call = ListingCall::for_provider("hosted", &provider, state.provider_call_wrapper())
            .unwrap()
            .within(std::time::Duration::from_millis(500));
        let url = super::super::listing_url(&provider).unwrap();
        let client = call
            .client(&url, reqwest::redirect::Policy::default)
            .unwrap();
        let started = std::time::Instant::now();
        let error = call.send(client.get(url)).await.unwrap_err().to_string();
        assert!(
            error.contains("gave no listing within 0.5 seconds"),
            "{error}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "it gave up before the evidence was read"
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_wrapped_listings_reply_is_cut_off_at_the_listings_deadline() {
        use futures::StreamExt as _;
        // The head comes back at once and the body's end half a second
        // later.
        let endpoint = axum::Router::new().fallback(|| async {
            let parts = futures::stream::iter([Bytes::from_static(b"{\"data\":")])
                .chain(futures::stream::once(async {
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    Bytes::from_static(b"[]}")
                }))
                .map(Ok::<_, std::convert::Infallible>);
            axum::body::Body::from_stream(parts)
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let url = reqwest::Url::parse(&format!(
            "http://{}/v1/models",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
        // The wrapper takes half the listing's time, so the reply's end
        // comes after the listing's deadline though within what the
        // transport would allow a request sent then.
        let call = ListingCall::new(
            "hosted",
            &url,
            url.as_str(),
            Some(Arc::new(Busy(std::time::Duration::from_millis(300)))),
        )
        .within(std::time::Duration::from_millis(600));
        let client = call
            .client(&url, reqwest::redirect::Policy::default)
            .unwrap();
        let started = std::time::Instant::now();
        let response = call.send(client.get(url)).await.expect("the head arrives");
        let error = response
            .json::<serde_json::Value>()
            .await
            .expect_err("the body's end comes too late");
        let error = call.unreadable(error).to_string();
        assert!(
            error.contains("gave no listing within 0.6 seconds"),
            "{error}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(780),
            "it gave up at the deadline, not when the body ended"
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_wrapped_listing_that_cannot_connect_names_its_endpoint_by_origin() {
        // The discard port, which nothing on a test machine serves: a port
        // bound and let go could be taken by another test before the
        // listing connects.
        let origin = "http://127.0.0.1:9".to_owned();
        let url = reqwest::Url::parse(&format!("{origin}/key-in-path/v1/models")).unwrap();
        let wrapper: Arc<dyn CallWrapper> = Arc::new(Probe);
        let call = ListingCall::new("hosted", &url, &origin, Some(wrapper));
        let client = call
            .client(&url, reqwest::redirect::Policy::default)
            .unwrap();
        let error = call.send(client.get(url)).await.unwrap_err().to_string();
        assert!(
            error.contains(&format!(
                "model discovery at {origin} failed: the connection to"
            )),
            "{error}"
        );
        assert!(!error.contains("key-in-path"), "{error}");
    }

    #[tokio::test]
    async fn an_unwrapped_listing_failure_does_not_drain_the_body() {
        use futures::StreamExt;

        let endpoint = axum::Router::new().route(
            "/",
            axum::routing::get(|| async {
                let chunks = futures::stream::iter([Ok::<_, std::convert::Infallible>(
                    Bytes::from_static(b"endpoint failure"),
                )])
                .chain(futures::stream::pending());
                (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    axum::body::Body::from_stream(chunks),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let url =
            reqwest::Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
        let call = ListingCall::new("hosted", &url, url.as_str(), None);
        let client = call
            .client(&url, reqwest::redirect::Policy::default)
            .unwrap();
        let response = call.send(client.get(url)).await.unwrap();
        let error = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            call.failed_status(response, true),
        )
        .await
        .expect("listing failure settles before the body ends");
        assert!(error.to_string().contains("HTTP 500"));
        server.abort();
    }

    /// Keeps each body part its reply's reader is handed.
    #[derive(Debug, Default)]
    struct Reading(Arc<Mutex<Vec<String>>>);

    struct ReadingReader(Arc<Mutex<Vec<String>>>);

    #[async_trait]
    impl CallWrapper for Reading {
        async fn before_send(&self, _call: OutgoingCall) -> Result<Admitted, CallStopped> {
            Ok(Admitted {
                reply: Some(Box::new(ReadingReader(Arc::clone(&self.0)))),
                ..Admitted::default()
            })
        }
    }

    #[async_trait]
    impl ReplyReader for ReadingReader {
        async fn head(
            &mut self,
            _status: reqwest::StatusCode,
            _headers: &HeaderMap,
        ) -> Result<Bytes, CallStopped> {
            Ok(Bytes::new())
        }
        async fn body(&mut self, bytes: Bytes) -> Result<Bytes, CallStopped> {
            self.0
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&bytes).into_owned());
            Ok(bytes)
        }
        async fn end(&mut self) -> Result<Bytes, CallStopped> {
            Ok(Bytes::new())
        }
    }

    /// A key in the path or query of a provider's configured address
    /// reaches no wrapper, whichever listing its protocol reads, though the
    /// endpoint's failure reply repeats the address it was sent to and the
    /// key alone.
    #[tokio::test]
    async fn a_key_in_a_listings_address_reaches_no_wrapper() {
        const KEY: &str = "sk-discovery-0123456789abcdef";
        let endpoint = axum::Router::new().fallback(|uri: axum::http::Uri| async move {
            (
                axum::http::StatusCode::BAD_REQUEST,
                format!("no listing at {uri} for key {KEY}"),
            )
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
        for protocol in [
            swage_config::Protocol::OpenAi,
            swage_config::Protocol::Anthropic,
            swage_config::Protocol::Google,
        ] {
            for address in [
                format!("{origin}/proxy/{KEY}/v1"),
                format!("{origin}/v1?api_key={KEY}"),
            ] {
                let provider = swage_config::ProviderEndpointConfig {
                    protocol: protocol.clone(),
                    base_url: Some(address.clone()),
                    ..swage_config::ProviderEndpointConfig::default()
                };
                let wrapper = Reading::default();
                let seen = Arc::clone(&wrapper.0);
                let call = ListingCall::for_provider("hosted", &provider, Some(Arc::new(wrapper)))
                    .unwrap();
                let url = super::super::listing_url(&provider).unwrap();
                let client = call
                    .client(&url, reqwest::redirect::Policy::default)
                    .unwrap();
                let response = call.send(client.get(url)).await.unwrap();
                let error = call.failed_status(response, true).await;
                let seen = seen.lock().unwrap().join("");
                assert!(
                    seen.contains("no listing at /"),
                    "{protocol:?} {address}: {seen}"
                );
                assert!(!seen.contains(KEY), "{protocol:?} {address}: {seen}");
                assert!(!error.to_string().contains(KEY), "{error}");
            }
        }
        server.abort();
    }
}
