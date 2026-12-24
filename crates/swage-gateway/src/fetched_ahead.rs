//! Refusing a request a browser makes ahead of the click it is for.
//!
//! A page can have a browser fetch a link's destination, or load and run it
//! out of sight, before anyone follows the link: by speculation rules in the
//! page or its headers, or by `<link rel="prefetch">` and `rel="prerender"`.
//! The page need not be the destination's own, and the click then opens the
//! answer the browser kept, with no request made at that moment. In the
//! browser an agent drives, that put an answer of the gateway's on a page:
//! the requests are held and judged there as they are made
//! (`browser/own_address.rs`), and one made ahead passes no hold.
//!
//! The browser says of each such request, a redirect's and a prerendered
//! page's own included, that it is one, in `Sec-Purpose`, which no page can
//! set or take away. The gateway answers none of them, whichever browser
//! asks: a refused one is not kept, so the click makes its request as any
//! other does, and a person's browser that fetches the gateway's page while
//! they type its address loads it when they arrive.

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::error::ApiError;

/// The header a browser says a request's purpose in, where it has one
/// beyond the use of the answer now.
const PURPOSE: &str = "sec-purpose";

/// Refuse a request made ahead of a click; serve everything else.
pub async fn refuse_fetched_ahead(request: Request<Body>, next: Next) -> Response {
    if !is_fetched_ahead(request.headers()) {
        return next.run(request).await;
    }
    tracing::debug!(
        path = request.uri().path(),
        "refused a request a browser made ahead of a click"
    );
    let mut response = ApiError::forbidden(
        "refused: a browser asked for this ahead of a click; open it to load it",
    )
    .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Whether `Sec-Purpose` names a prefetch, as it does for a prerender too
/// (`prefetch;prerender`).
fn is_fetched_ahead(headers: &HeaderMap) -> bool {
    headers.get_all(PURPOSE).iter().any(|purpose| {
        purpose
            .as_bytes()
            .split(|byte| matches!(byte, b';' | b','))
            .any(|word| word.trim_ascii().eq_ignore_ascii_case(b"prefetch"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_made_ahead_where_its_purpose_says_so() {
        let told = |purpose: Option<&'static str>| {
            let mut headers = HeaderMap::new();
            headers.extend(purpose.map(|purpose| {
                (
                    header::HeaderName::from_static(PURPOSE),
                    HeaderValue::from_static(purpose),
                )
            }));
            is_fetched_ahead(&headers)
        };
        for ahead in [
            "prefetch",
            "prefetch;prerender",
            "prefetch;anonymous-client-ip",
            "Prefetch ; prerender",
        ] {
            assert!(told(Some(ahead)), "{ahead}");
        }
        assert!(!told(None));
        assert!(!told(Some("something-else")));
    }
}
