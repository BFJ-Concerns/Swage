//! The page token: how the gateway's own page shows a WebSocket is its own.
//!
//! A browser lets any page open a WebSocket to any address, and on the
//! handshake it says nothing the gateway can trust about which page is
//! asking once a proxy has rewritten the address. So the gateway's page
//! carries a credential another site's page cannot get: it reads the token
//! from the gateway in a same-origin response, which the browser lets no
//! other site's page read, and presents it on the URL of each socket it
//! opens.
//!
//! The token is the gateway's for one run: made when the gateway starts,
//! held in memory only, the same for every page, and gone when the process
//! exits. A page reads it afresh for each socket it opens, so a page that
//! outlives a restart reconnects with the new run's token. It says only
//! that a page loaded from the gateway is asking; it admits nobody, and a
//! client beyond loopback still needs the pairing token
//! ([`super::access`]).

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// The gateway's page token for this run, as `GET /api/page-token` answers.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct PageTokenResponse {
    pub page_token: String,
}

/// The query a WebSocket URL carries to present the page token:
/// `…/ws?page_token=<token>`.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct PageTokenQuery {
    pub page_token: String,
}

/// The header the gateway's own page sets on every request that can change
/// something, so that the request is served where the browser sends no
/// `Sec-Fetch-Site` and a proxy has rewritten the address `Origin` is
/// compared with. A browser sends this header for a page on another site
/// only after a CORS preflight the gateway answers, and the gateway answers
/// none; a form post cannot carry it at all.
pub const PAGE_REQUEST_HEADER: &str = "x-swage-page-request";
