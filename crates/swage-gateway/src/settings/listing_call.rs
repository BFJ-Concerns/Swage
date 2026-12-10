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
