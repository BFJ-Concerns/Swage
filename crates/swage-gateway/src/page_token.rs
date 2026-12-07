//! The page token: what the gateway's own page shows on a WebSocket to
//! prove a page loaded from the gateway is asking.
//!
//! A WebSocket handshake tells the gateway nothing it can trust about the
//! page behind it once a proxy has rewritten the address: the browser sends
//! the page's `Origin`, but no word of its own on whether that page is the
//! gateway's. So the gateway's page carries a credential instead. It reads
//! the token from [`get_page_token`] and presents it in the query of each
//! socket it opens ([`PageToken::presented_on`]).
//!
//! What keeps the token from another site's page is the browser: the answer
//! carries no cross-origin permission, so only a page of the origin it was
//! fetched from can read it, however that origin reaches the gateway —
//! directly, by another machine's name, through a proxy, in the desktop
//! shell's window, or through the frontend's development server, which
//! forwards `/api`. None of them needs anything of its own. The token is
//! not kept from a client that is no page: the command line, a device or a
//! script sends no `Origin`, is not asked for it, and could read it anyway.
//! It proves which page is asking and admits nobody; the access gate
//! ([`crate::access_gate`]) is what admits, and the issuing route sits
//! behind it like any other.
//!
//! The token lasts one run of the gateway. [`PageToken::generate`] makes it
//! when the state is built; it is held in memory, never written down, and
//! is the same for every page until the process exits. The answer is never
//! cached and the page reads it afresh for each socket, so a page that
//! outlives a restart reconnects with the new run's token.
//!
//! A page reached through a rebound DNS name is, to the browser, a page of
//! the address it was loaded from, and reads the token like any other; the
//! token does not tell it apart.

use axum::extract::{Query, State};
use axum::http::{HeaderName, HeaderValue, Uri, header};
use axum::response::{IntoResponse, Response};
use swage_protocol::client::page_token::{PageTokenQuery, PageTokenResponse};

use crate::access_gate::{constant_time_eq, random_hex};
use crate::state::AppState;

/// The header that has a browser withhold the answer from another origin's
/// page even where that page asks without wanting to read it.
const CROSS_ORIGIN_RESOURCE_POLICY: HeaderName =
    HeaderName::from_static("cross-origin-resource-policy");

/// This run's page token. It has no `Debug`, so no log line prints it.
pub struct PageToken(String);

impl PageToken {
    /// A new token, unguessable and unrelated to any before it.
    pub fn generate() -> Self {
        Self(random_hex(32))
    }

    /// The token itself, for a test that presents it.
    #[cfg(test)]
    pub(crate) fn value(&self) -> &str {
        &self.0
    }

    /// Whether a request to `uri` presents this run's token in its query.
    pub fn presented_on(&self, uri: &Uri) -> bool {
        Query::<PageTokenQuery>::try_from_uri(uri).is_ok_and(|Query(presented)| {
            constant_time_eq(self.0.as_bytes(), presented.page_token.as_bytes())
        })
    }
}

/// `GET /api/page-token` — this run's token, for the page that asked to
/// read and no cache to keep.
pub async fn get_page_token(State(state): State<AppState>) -> Response {
    let mut response = axum::Json(PageTokenResponse {
        page_token: state.page_token.0.clone(),
    })
    .into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        CROSS_ORIGIN_RESOURCE_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    response
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use swage_protocol::client::routes::PAGE_TOKEN_PATH;
    use swage_storage::store::{Storage, TopicStore};
    use tower::ServiceExt;

    use super::*;
    use crate::test_support::{MockProvider, MockStorage};

    fn state() -> AppState {
        let storage = Arc::new(MockStorage::new());
        AppState::for_test(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        )
    }

    fn socket_uri(query: &str) -> Uri {
        format!("/api/work-surface/ws{query}").parse().unwrap()
    }

    /// The page reads the token where the route manifest says, in an answer
    /// no cache keeps and no other origin's page is let read.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_token_is_issued_uncached_and_to_its_own_origin_only() {
        let state = state();
        let response = crate::server::build_router(state.clone())
            .oneshot(
                Request::builder()
                    .uri(PAGE_TOKEN_PATH)
                    .header("origin", "http://127.0.0.1:8000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let headers = response.headers();
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(headers["cross-origin-resource-policy"], "same-origin");
        assert!(
            !headers.contains_key("access-control-allow-origin"),
            "a cross-origin permission would hand the token to another site's page"
        );
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let issued: PageTokenResponse = serde_json::from_slice(&body).unwrap();
        assert!(
            state
                .page_token
                .presented_on(&socket_uri(&format!("?page_token={}", issued.page_token)))
        );
    }

    /// Only this run's token counts, wherever it sits in the query: not an
    /// absent one, another run's, or the pairing token's parameter.
    #[test]
    fn only_this_runs_token_is_taken_as_presented() {
        let token = PageToken::generate();
        let value = &token.0;
        assert!(token.presented_on(&socket_uri(&format!("?page_token={value}"))));
        assert!(token.presented_on(&socket_uri(&format!("?token=paired&page_token={value}"))));
        assert!(!token.presented_on(&socket_uri("")));
        assert!(!token.presented_on(&socket_uri("?page_token=")));
        assert!(!token.presented_on(&socket_uri(&format!("?token={value}"))));
        let another_run = PageToken::generate();
        assert!(!token.presented_on(&socket_uri(&format!("?page_token={}", another_run.0))));
    }
}
