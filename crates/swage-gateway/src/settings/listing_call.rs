//! A model listing read from a provider's endpoint, sent through what the
//! install stands around its provider calls as a turn's request is.

use std::sync::Arc;

use reqwest::header::HeaderValue;
use swage_provider::CallWrapper;
use swage_provider::call_wrapper::{SendError, stopped_in};

use crate::error::ApiError;

/// Where a listing goes and what stands around it.
pub(super) struct ListingCall {
    provider_id: String,
    /// The endpoint by its origin alone, as an error names it.
    endpoint: String,
    wrapper: Option<Arc<dyn CallWrapper>>,
}

impl ListingCall {
    pub(super) fn new(
        provider_id: &str,
        url: &reqwest::Url,
        wrapper: Option<Arc<dyn CallWrapper>>,
    ) -> Self {
        Self {
            provider_id: provider_id.to_owned(),
            endpoint: super::endpoint_origin(url),
            wrapper,
        }
    }

    pub(super) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// The client `builder` describes for requests to `url`, made to follow
    /// no redirect where a wrapper stands around the listing.
    pub(super) fn client(
        &self,
        url: &reqwest::Url,
        builder: impl Fn() -> reqwest::ClientBuilder,
    ) -> Result<reqwest::Client, ApiError> {
        swage_provider::http::build_client_for(url.as_str(), || {
            swage_provider::http::under_wrapper(self.wrapper.as_ref(), builder())
        })
        .map_err(|reason| {
            ApiError::validation(format!(
                "model discovery at {} failed: {reason}",
                self.endpoint
            ))
        })
    }

    /// Send one request of the listing.
    pub(super) async fn send(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, ApiError> {
        swage_provider::call_wrapper::send(self.wrapper.as_ref(), &self.provider_id, request)
            .await
            .map_err(|error| match error {
                SendError::Stopped(stopped) => self.stopped(&stopped.reason),
                SendError::Transport(error) => self.failed(error),
            })
    }

    /// A reply that could not be read: stopped part-way, or not a listing.
    pub(super) fn unreadable(&self, error: reqwest::Error) -> ApiError {
        match stopped_in(&error) {
            Some(stopped) => self.stopped(&stopped.reason),
            None => ApiError::validation(format!(
                "model discovery at {} answered with an unreadable listing: {}",
                self.endpoint,
                error.without_url()
            )),
        }
    }

    /// A reply with a failure status. Its body is read only so that what
    /// stands around the call reads it whole, and may stop the call there.
    pub(super) async fn failed_status(&self, response: reqwest::Response) -> ApiError {
        let status = response.status();
        match swage_provider::http::failure_text(response).await {
            Err(stopped) => self.stopped(&stopped.reason),
            Ok(_) => ApiError::validation(format!(
                "model discovery at {} returned HTTP {status}",
                self.endpoint
            )),
        }
    }

    fn failed(&self, error: reqwest::Error) -> ApiError {
        ApiError::validation(format!(
            "model discovery at {} failed: {}",
            self.endpoint,
            error.without_url()
        ))
    }

    fn stopped(&self, reason: &str) -> ApiError {
        ApiError::validation(format!(
            "model discovery at {} was stopped: {reason}",
            self.endpoint
        ))
    }
}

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
        let call = ListingCall::new("hosted", &failing, Some(Arc::clone(&wrapper)));
        let client = call.client(&failing, reqwest::Client::builder).unwrap();
        let response = call.send(client.get(failing)).await.unwrap();
        let error = call.failed_status(response).await;
        assert!(
            error.to_string().contains("was stopped: PROBE-BODY-STOP"),
            "{error}"
        );

        let moved = reqwest::Url::parse(&format!("{base_url}/moved")).unwrap();
        let call = ListingCall::new("hosted", &moved, Some(wrapper));
        let client = call.client(&moved, reqwest::Client::builder).unwrap();
        let response = call.send(client.get(moved)).await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(*redirected.lock().unwrap(), 0);
        server.abort();
    }
}
