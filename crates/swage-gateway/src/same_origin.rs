//! Refusing a page from another site.
//!
//! A browser lets any page open a WebSocket to any address and send a
//! request that needs no preflight — a form post, an upload, a bodiless
//! `POST` — to the gateway, and on loopback the gateway asks for no token.
//! What the browser always adds to such a request is the `Origin` of the
//! page that made it. So a WebSocket upgrade, or a request that can change
//! something, that a page on another site made is refused.
//!
//! A request that can change something is one with any method but `GET`,
//! `HEAD` and `OPTIONS`: no route changes anything under those
//! ([`swage_protocol::client::routes::Route::effect`]), and none may. An
//! image or a link on another site's page sends a `GET` with no `Origin`,
//! and over plain HTTP to another machine's name with nothing at all to say
//! a page sent it, so a change made under `GET` could not be refused here.
//!
//! Which site made it, the browser says itself where it sends
//! `Sec-Fetch-Site`, which no page can set and a proxy passes on unchanged:
//! `same-origin` for the gateway's own page wherever it was loaded from.
//! Browsers send it only to an `https` or loopback address, though. A page
//! loaded over plain HTTP by another machine's name or address gets none,
//! and a browser sends none on a WebSocket handshake. Without it a request
//! is judged by its `Origin` against the address the request was sent to:
//! its `Host`, or the `X-Forwarded-Host` a proxy that rewrites `Host` adds.
//! A request with no `Origin` — the command-line client, a device, a
//! channel, a script — is not a page's and is served as before.
//!
//! Behind a proxy that rewrites `Host` and adds no `X-Forwarded-Host`, that
//! comparison would refuse the gateway's own page, so the page says it is
//! the gateway's in a way another site's page cannot. A socket presents this
//! run's page token ([`crate::page_token`]), which only a page of the
//! gateway's own origin can read. Any other request that can change
//! something carries [`PAGE_REQUEST_HEADER`], which a browser sends for
//! another site's page only after a CORS preflight the gateway answers;
//! the gateway answers none, and a form post cannot carry a header at all.
//! A proxy must pass both on unchanged.

use axum::body::Body;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use swage_protocol::client::page_token::PAGE_REQUEST_HEADER;

use crate::error::ApiError;
use crate::page_token::PageToken;

/// The header a proxy adds naming the address a client asked for.
const FORWARDED_HOST: &str = "x-forwarded-host";

/// The header a browser adds saying whose page made the request.
const FETCH_SITE: &str = "sec-fetch-site";

/// Refuse a WebSocket upgrade or a changing request a page on another site
/// made; serve everything else.
pub async fn same_origin_middleware(
    State(page_token): State<Arc<PageToken>>,
    request: Request<Body>,
    next: Next,
) -> Response {
    match refusal(&request, &page_token) {
        Some(refusal) => refusal.into_response(),
        None => next.run(request).await,
    }
}

fn refusal(request: &Request<Body>, page_token: &PageToken) -> Option<ApiError> {
    let headers = request.headers();
    let origin = headers.get(header::ORIGIN)?.to_str().unwrap_or("null");
    if !can_change_anything(request.method(), headers) {
        return None;
    }
    let page_says_its_own = if is_upgrade(headers) {
        page_token.presented_on(request.uri())
    } else {
        headers.contains_key(PAGE_REQUEST_HEADER)
    };
    if page_says_its_own {
        return None;
    }
    let same_site = match headers.get(FETCH_SITE) {
        // `none` is a request the person made themselves, such as a typed
        // address; neither it nor the gateway's own page is another site's.
        Some(site) => matches!(site.to_str(), Ok("same-origin" | "none")),
        None => origin_authority(origin)
            .is_some_and(|origin| addressed_hosts(request).iter().any(|host| host == &origin)),
    };
    if same_site {
        return None;
    }
    tracing::warn!(
        origin,
        path = request.uri().path(),
        "refused a request a page on another site made"
    );
    Some(ApiError::forbidden(format!(
        "refused: this request came from a page at {origin}, which is not this gateway's address"
    )))
}

/// A WebSocket upgrade, or a method other than the reading ones.
fn can_change_anything(method: &Method, headers: &HeaderMap) -> bool {
    is_upgrade(headers) || !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

/// A WebSocket upgrade.
fn is_upgrade(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
}

/// The `host[:port]` of a serialised origin, lower-cased; `None` for an
/// opaque origin (`null`) or one that is not `scheme://authority`.
fn origin_authority(origin: &str) -> Option<String> {
    let (_, rest) = origin.split_once("://")?;
    let authority = rest.trim_end_matches('/');
    (!authority.is_empty() && !authority.contains('/')).then(|| authority.to_ascii_lowercase())
}

/// The addresses the request was sent to: its `Host` (or the request
/// target's authority, as HTTP/2 carries it) and a proxy's
/// `X-Forwarded-Host`, each lower-cased.
fn addressed_hosts(request: &Request<Body>) -> Vec<String> {
    let headers = request.headers();
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .or_else(|| {
            request
                .uri()
                .authority()
                .map(|authority| authority.to_string())
        });
    let forwarded = headers
        .get(FORWARDED_HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(|value| value.trim().to_owned());
    host.into_iter()
        .chain(forwarded)
        .map(|host| host.to_ascii_lowercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::routing::{get, post};
    use tower::ServiceExt;

    use super::*;

    fn router() -> Router {
        router_with(Arc::new(PageToken::generate()))
    }

    fn router_with(page_token: Arc<PageToken>) -> Router {
        Router::new()
            .route("/api/change", post(|| async { "changed" }))
            .route("/api/read", get(|| async { "read" }))
            .layer(axum::middleware::from_fn_with_state(
                page_token,
                same_origin_middleware,
            ))
    }

    async fn status(method: &str, path: &str, headers: &[(&str, &str)]) -> u16 {
        status_on(router(), method, path, headers).await
    }

    async fn status_on(router: Router, method: &str, path: &str, headers: &[(&str, &str)]) -> u16 {
        let mut builder = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        router
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    /// A page on another port of the same machine cannot change anything or
    /// open a socket; nor can a page whose origin is opaque.
    #[tokio::test]
    async fn a_page_from_another_site_is_refused() {
        let other = [
            ("host", "127.0.0.1:3000"),
            ("origin", "http://127.0.0.1:8000"),
        ];
        assert_eq!(status("POST", "/api/change", &other).await, 403);
        let socket = [
            ("host", "127.0.0.1:3000"),
            ("origin", "http://127.0.0.1:8000"),
            ("upgrade", "websocket"),
        ];
        assert_eq!(status("GET", "/api/read", &socket).await, 403);
        let opaque = [("host", "127.0.0.1:3000"), ("origin", "null")];
        assert_eq!(status("POST", "/api/change", &opaque).await, 403);
        for site in ["cross-site", "same-site"] {
            let marked = [
                ("host", "127.0.0.1:3000"),
                ("origin", "http://127.0.0.1:8000"),
                ("sec-fetch-site", site),
            ];
            assert_eq!(status("POST", "/api/change", &marked).await, 403, "{site}");
        }
    }

    /// The browser's own word that the gateway's page made the request is
    /// taken however a proxy rewrote the address, `X-Forwarded-Host` or not.
    #[tokio::test]
    async fn the_gateways_page_behind_a_proxy_that_rewrites_host_is_served() {
        let proxied = [
            ("host", "127.0.0.1:3000"),
            ("origin", "https://swage.example"),
            ("sec-fetch-site", "same-origin"),
        ];
        assert_eq!(status("POST", "/api/change", &proxied).await, 200);
        let socket = [
            ("host", "127.0.0.1:3000"),
            ("origin", "https://swage.example"),
            ("sec-fetch-site", "same-origin"),
            ("upgrade", "websocket"),
        ];
        assert_eq!(status("GET", "/api/read", &socket).await, 200);
    }

    /// Every way in that is the gateway's own address is served: the page
    /// it serves, another machine's name for it, a proxy that rewrites
    /// `Host`, the development server's forwarding, and a client that sends
    /// no `Origin` at all.
    #[tokio::test]
    async fn the_gateways_own_pages_and_clients_without_an_origin_are_served() {
        let own = [
            ("host", "127.0.0.1:3000"),
            ("origin", "http://127.0.0.1:3000"),
        ];
        assert_eq!(status("POST", "/api/change", &own).await, 200);
        let named = [("host", "Box.lan:3000"), ("origin", "http://box.lan:3000")];
        assert_eq!(status("POST", "/api/change", &named).await, 200);
        let proxied = [
            ("host", "127.0.0.1:3000"),
            ("x-forwarded-host", "swage.example"),
            ("origin", "https://swage.example"),
        ];
        assert_eq!(status("POST", "/api/change", &proxied).await, 200);
        let development = [
            ("host", "localhost:5173"),
            ("origin", "http://localhost:5173"),
        ];
        assert_eq!(status("POST", "/api/change", &development).await, 200);
        assert_eq!(
            status("POST", "/api/change", &[("host", "127.0.0.1:3000")]).await,
            200
        );
        let reading = [
            ("host", "127.0.0.1:3000"),
            ("origin", "http://127.0.0.1:8000"),
        ];
        assert_eq!(status("GET", "/api/read", &reading).await, 200);
    }

    /// A page loaded over plain HTTP by another machine's name gets no
    /// `Sec-Fetch-Site`; behind a proxy that rewrites `Host` and adds no
    /// `X-Forwarded-Host`, its writes are served by the header it sets on
    /// them, and refused without it.
    #[tokio::test]
    async fn a_write_carrying_the_page_header_is_served() {
        let proxied = [
            ("host", "127.0.0.1:3000"),
            ("origin", "http://box.lan:8080"),
        ];
        assert_eq!(status("POST", "/api/change", &proxied).await, 403);
        let marked = [
            ("host", "127.0.0.1:3000"),
            ("origin", "http://box.lan:8080"),
            (PAGE_REQUEST_HEADER, "1"),
        ];
        assert_eq!(status("POST", "/api/change", &marked).await, 200);
    }

    /// A socket that presents this run's page token is the gateway's own
    /// page's, however a proxy rewrote the address; one with no token or
    /// another run's is judged as any other.
    #[tokio::test]
    async fn a_socket_presenting_the_page_token_is_served() {
        let page_token = Arc::new(PageToken::generate());
        let headers = [
            ("host", "127.0.0.1:3000"),
            ("origin", "https://swage.example"),
            ("upgrade", "websocket"),
        ];
        let presented = format!("/api/read?page_token={}", page_token.value());
        let router = router_with(Arc::clone(&page_token));
        assert_eq!(
            status_on(router.clone(), "GET", &presented, &headers).await,
            200
        );
        assert_eq!(
            status_on(router.clone(), "GET", "/api/read", &headers).await,
            403
        );
        let other_run = format!("/api/read?page_token={}", PageToken::generate().value());
        assert_eq!(status_on(router, "GET", &other_run, &headers).await, 403);
    }
}
