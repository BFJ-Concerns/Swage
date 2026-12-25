//! The token gate on a gateway bound beyond loopback (C41, C69).
//!
//! Bound to `127.0.0.1` the gateway is reachable only from its own machine
//! and asks nothing of a request. Bound to a private network address it asks
//! every request from beyond loopback for its token — a bearer header, the
//! `X-Swage-Token` header, the `swage_token` cookie a paired browser carries,
//! or a `token` query parameter for a WebSocket a browser cannot add headers
//! to. A request from the gateway's own machine is always admitted: that
//! machine is where pairing codes are issued and where the CLI runs. It
//! comes over loopback, or, where the gateway is bound to one address and so
//! may not listen on loopback at all, from any address the machine holds.
//!
//! The token lives in one file under the data root, generated once when the
//! gateway first starts without one. A client gets it by redeeming a
//! one-time pairing code that only a request from the gateway's own machine
//! can issue, and the gateway sets it as a cookie on pairing so a browser
//! remembers it without the page keeping it. A few wrong codes spend every
//! outstanding code, so a code cannot be found by trying them all; the
//! person pairing issues a new one. Relaxing the gate — `warn` admits and logs, `off`
//! admits — is install-wide configuration (`[server] access`), recorded like
//! any other security relaxation and shown as relaxed.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Duration, Utc};
use rand::RngExt;
use sha2::{Digest, Sha384};
use swage_protocol::client::access::{
    AccessGateMode, AccessStatusResponse, PairClientRequest, PairClientResponse,
    PairingCodeResponse,
};
use swage_protocol::client::error::ErrorCode;

use crate::error::ApiError;
use crate::state::AppState;

/// The file under the data root that holds the gateway's token.
pub const TOKEN_FILE: &str = "gateway-token";
/// The cookie a paired browser carries.
pub const TOKEN_COOKIE: &str = "swage_token";
/// How long a browser keeps the pairing cookie: the 400 days browsers allow
/// at most, so a paired browser stays paired across restarts.
const TOKEN_COOKIE_MAX_AGE_SECS: u32 = 400 * 24 * 60 * 60;
/// The header a paired CLI or desktop app sends.
pub const TOKEN_HEADER: &str = "x-swage-token";
/// How long an issued pairing code may wait to be redeemed.
pub const PAIRING_CODE_LIFETIME: Duration = Duration::minutes(10);
/// How many wrong codes the pairing route takes before it spends every
/// outstanding code. Issuing a code starts the count again.
pub const WRONG_PAIRING_CODES_ALLOWED: u32 = 5;
/// Where the gateway's own machine asks for a pairing code.
pub const PAIRING_CODES_PATH: &str = "/api/pair/codes";
/// Routes every client must reach before it is paired: liveness, pairing
/// itself, and the device link, whose first frame carries the device's
/// registered shared token and is refused without it — a device client has
/// no gateway token to present. The frontend's own assets are outside
/// `/api/` and never gated.
const UNGATED_PATHS: &[&str] = &[
    "/api/health",
    "/api/access",
    "/api/pair",
    "/api/devices/connect",
];

/// The gate as this gateway runs it.
#[derive(Debug)]
pub struct AccessGate {
    /// Whether the bound address reaches beyond loopback; `false` means the
    /// gate never applies, whatever the mode.
    beyond_loopback: bool,
    /// Whether the gateway is bound to one specific address, which its own
    /// machine does not reach over loopback.
    bound_to_one_address: bool,
    token: Option<String>,
    pairing: Mutex<PairingCodes>,
}

/// The outstanding pairing codes and the wrong codes tried against them.
#[derive(Debug, Default)]
struct PairingCodes {
    expiry_by_code: HashMap<String, DateTime<Utc>>,
    wrong_codes: u32,
}

impl AccessGate {
    /// A gate that never applies — the default a state is built with until
    /// startup reads the binding and the token.
    pub fn open() -> Self {
        Self {
            beyond_loopback: false,
            bound_to_one_address: false,
            token: None,
            pairing: Mutex::default(),
        }
    }

    /// The gate for a gateway binding `host`, with the token read from the
    /// data root or generated there when absent.
    pub fn for_binding(config_root: &Path, host: &str) -> std::io::Result<Self> {
        let beyond_loopback = !host_is_loopback(host);
        let token = load_or_create_token(&config_root.join(TOKEN_FILE))?;
        Ok(Self {
            beyond_loopback,
            bound_to_one_address: is_one_address(host),
            token: Some(token),
            pairing: Mutex::default(),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_token(host: &str, token: &str) -> Self {
        Self {
            beyond_loopback: !host_is_loopback(host),
            bound_to_one_address: is_one_address(host),
            token: Some(token.to_owned()),
            pairing: Mutex::default(),
        }
    }

    /// Whether `peer` is the gateway's own machine: loopback, or, for a
    /// gateway bound to one address, any address one of the machine's
    /// interfaces holds now; where they cannot be read, loopback alone. The
    /// peer is not always the bound address: a rule that rewrites the source
    /// of what leaves a network, as Docker adds for each bridge, applies to a
    /// connection from a bridge's address to itself, and the gateway sees it
    /// come from another of the machine's addresses. No other machine
    /// completes a connection from an address this one holds.
    ///
    /// A gateway bound to every address is reached over loopback, so there
    /// only loopback is taken. A dual-stack listener reports an IPv4 peer as
    /// IPv4-mapped IPv6 (`::ffff:127.0.0.1`), so the address is judged in its
    /// canonical form.
    fn is_own_machine(&self, peer: IpAddr) -> bool {
        let peer = peer.to_canonical();
        peer.is_loopback()
            || (self.bound_to_one_address
                && swage_provider::own_addresses::is_held(peer).unwrap_or_else(|error| {
                    tracing::warn!(%error, %peer, "cannot read this machine's interfaces; the peer is taken as another machine");
                    false
                }))
    }

    /// Whether the binding reaches beyond loopback at all.
    pub fn beyond_loopback(&self) -> bool {
        self.beyond_loopback
    }

    /// Whether requests from beyond loopback are asked for the token under
    /// `mode` — the active configuration's `[server] access`, read per
    /// request so a relaxation applies without a restart.
    pub fn gated(&self, mode: AccessGateMode) -> bool {
        self.beyond_loopback && mode != AccessGateMode::Off
    }

    /// Whether a request carrying `presented` is admitted.
    fn admits(&self, presented: Option<&str>) -> bool {
        match (&self.token, presented) {
            (Some(token), Some(presented)) => {
                constant_time_eq(token.as_bytes(), presented.as_bytes())
            }
            _ => false,
        }
    }

    /// The name a browser keeps a person's unsent writing under: it stands
    /// for this install and its token together and gives neither away, and
    /// a browser holding writing kept under another name removes it unread.
    fn kept_for(&self) -> Option<String> {
        let mut hasher = Sha384::new();
        hasher.update(b"swage: what a browser keeps for a person\0");
        hasher.update(self.token.as_ref()?.as_bytes());
        let digest = hasher.finalize();
        Some(digest[..16].iter().fold(String::new(), |mut name, byte| {
            let _ = write!(name, "{byte:02x}");
            name
        }))
    }

    /// Issue a one-time pairing code.
    pub fn issue_pairing_code(&self) -> PairingCodeResponse {
        let code = pairing_code();
        let expires_at = Utc::now() + PAIRING_CODE_LIFETIME;
        let mut pairing = self.pairing.lock().unwrap_or_else(|e| e.into_inner());
        pairing
            .expiry_by_code
            .retain(|_, expiry| *expiry > Utc::now());
        pairing.expiry_by_code.insert(code.clone(), expires_at);
        pairing.wrong_codes = 0;
        PairingCodeResponse {
            pairing_code: code,
            expires_at,
        }
    }

    /// Redeem a pairing code for the token; a code is good once, and
    /// [`WRONG_PAIRING_CODES_ALLOWED`] wrong codes spend every outstanding one.
    pub fn redeem_pairing_code(&self, code: &str) -> Result<String, ApiError> {
        let mut pairing = self.pairing.lock().unwrap_or_else(|e| e.into_inner());
        let Some(expires_at) = pairing.expiry_by_code.remove(code.trim()) else {
            pairing.wrong_codes += 1;
            if pairing.wrong_codes >= WRONG_PAIRING_CODES_ALLOWED {
                pairing.expiry_by_code.clear();
                pairing.wrong_codes = 0;
                return Err(ApiError::validation(
                    "too many wrong pairing codes: every outstanding code is now spent; issue a new one on the gateway's machine with `swage gateway pair`".into(),
                ));
            }
            return Err(ApiError::validation(
                "pairing code was not found or has already been used".into(),
            ));
        };
        if expires_at < Utc::now() {
            return Err(ApiError::validation("pairing code has expired".into()));
        }
        self.token
            .clone()
            .ok_or_else(|| ApiError::internal("the gateway has no token to pair with".into()))
    }
}

/// Admit or refuse a request by the gate: loopback and the ungated routes
/// pass; otherwise the token must be presented, or the mode must be lenient.
pub async fn access_gate_middleware(
    State(state): State<AppState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let gate = &state.access_gate;
    let mode = state.active_config().server.access;
    if !gate.gated(mode) || !request.uri().path().starts_with("/api/") {
        return next.run(request).await;
    }
    let path = request.uri().path();
    if UNGATED_PATHS.contains(&path) {
        return next.run(request).await;
    }
    if gate.admits(presented_token(&request).as_deref()) || peer_is_local(gate, &request) {
        return next.run(request).await;
    }
    match mode {
        AccessGateMode::Token if path == PAIRING_CODES_PATH => {
            ApiError::new(ErrorCode::Unauthorised, codes_are_issued_elsewhere(peer(&request)))
                .into_response()
        }
        AccessGateMode::Token => ApiError::new(
            ErrorCode::Unauthorised,
            "this gateway is bound beyond loopback and admits paired clients only; run `swage gateway pair` on the machine the gateway runs on for a one-time code, and redeem it at /api/pair",
        )
        .into_response(),
        AccessGateMode::Warn => {
            tracing::warn!(
                path,
                "request from beyond loopback carried no token; admitted under [server] access = \"warn\""
            );
            next.run(request).await
        }
        AccessGateMode::Off => next.run(request).await,
    }
}

/// Whether the gate applies and whether this request would be admitted.
pub fn access_status(state: &AppState, request: &Request<Body>) -> AccessStatusResponse {
    let gate = &state.access_gate;
    let mode = state.active_config().server.access;
    let admitted = !gate.gated(mode)
        || peer_is_local(gate, request)
        || gate.admits(presented_token(request).as_deref());
    AccessStatusResponse {
        gated: gate.gated(mode),
        mode,
        admitted,
        kept_for: admitted.then(|| gate.kept_for()).flatten(),
    }
}

/// Why a request for a pairing code from `peer` was refused, and where one
/// comes from.
fn codes_are_issued_elsewhere(peer: Option<IpAddr>) -> String {
    let came_from = peer.map_or_else(String::new, |peer| {
        format!(" This request came from {}.", peer.to_canonical())
    });
    format!(
        "pairing codes are issued to the gateway's own machine only: run `swage gateway pair` on the machine the gateway runs on, inside its container if it runs in one.{came_from}"
    )
}

/// Issue a pairing code — from the gateway's own machine only.
pub fn issue_pairing_code(
    state: &AppState,
    peer: Option<SocketAddr>,
) -> Result<PairingCodeResponse, ApiError> {
    let gate = &state.access_gate;
    if !peer.is_some_and(|addr| gate.is_own_machine(addr.ip())) {
        return Err(ApiError::forbidden(codes_are_issued_elsewhere(
            peer.map(|addr| addr.ip()),
        )));
    }
    Ok(state.access_gate.issue_pairing_code())
}

/// Redeem a pairing code: the token in the body and as the browser's cookie.
pub fn pair_client(state: &AppState, request: PairClientRequest) -> Result<Response, ApiError> {
    let token = state
        .access_gate
        .redeem_pairing_code(&request.pairing_code)?;
    let cookie = format!(
        "{TOKEN_COOKIE}={token}; Path=/; Max-Age={TOKEN_COOKIE_MAX_AGE_SECS}; HttpOnly; SameSite=Strict"
    );
    let mut response = axum::Json(PairClientResponse { token }).into_response();
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie)
            .map_err(|_| ApiError::internal("token is not header-safe".into()))?,
    );
    Ok(response)
}

/// Whether `host` is one specific address, neither loopback nor a wildcard.
fn is_one_address(host: &str) -> bool {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    host.parse::<IpAddr>()
        .map(|ip| ip.to_canonical())
        .is_ok_and(|ip| !ip.is_loopback() && !ip.is_unspecified())
}

/// The address a request came from, where its connection is known.
fn peer(request: &Request<Body>) -> Option<IpAddr> {
    request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip())
}

/// Whether a request came from the gateway's own machine.
fn peer_is_local(gate: &AccessGate, request: &Request<Body>) -> bool {
    peer(request).is_some_and(|peer| gate.is_own_machine(peer))
}

/// Whether the request opens a WebSocket, the one client that cannot send a
/// header of its own and so may carry the token in its query.
fn is_websocket_upgrade(request: &Request<Body>) -> bool {
    request
        .headers()
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
}

/// The token a request presents, by any of the routes a client has.
fn presented_token(request: &Request<Body>) -> Option<String> {
    let headers = request.headers();
    if let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        && let Some(bearer) = value.strip_prefix("Bearer ")
    {
        return Some(bearer.trim().to_owned());
    }
    if let Some(value) = headers.get(TOKEN_HEADER).and_then(|v| v.to_str().ok()) {
        return Some(value.trim().to_owned());
    }
    if let Some(cookies) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for cookie in cookies.split(';') {
            if let Some((name, value)) = cookie.trim().split_once('=')
                && name == TOKEN_COOKIE
            {
                return Some(value.trim().to_owned());
            }
        }
    }
    if !is_websocket_upgrade(request) {
        return None;
    }
    request.uri().query().and_then(|query| {
        query.split('&').find_map(|pair| {
            pair.split_once('=')
                .filter(|(name, _)| *name == "token")
                .map(|(_, value)| value.to_owned())
        })
    })
}

fn host_is_loopback(host: &str) -> bool {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn load_or_create_token(path: &Path) -> std::io::Result<String> {
    match std::fs::read_to_string(path) {
        Ok(existing) if !existing.trim().is_empty() => return Ok(existing.trim().to_owned()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let token = random_hex(32);
    write_private(path, &token)?;
    Ok(token)
}

#[cfg(unix)]
fn write_private(path: &Path, body: &str) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    std::io::Write::write_all(&mut file, body.as_bytes())
}

#[cfg(not(unix))]
fn write_private(path: &Path, body: &str) -> std::io::Result<()> {
    std::fs::write(path, body)
}

pub(crate) fn random_hex(bytes: usize) -> String {
    let mut rng = rand::rng();
    (0..bytes)
        .map(|_| format!("{:02x}", rng.random::<u8>()))
        .collect()
}

/// A pairing code a person can read out: eight digits in two groups.
fn pairing_code() -> String {
    let mut rng = rand::rng();
    let number: u32 = rng.random_range(0..100_000_000);
    format!("{:04}-{:04}", number / 10_000, number % 10_000)
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Where the token file lives for a data root.
pub fn token_path(config_root: &Path) -> PathBuf {
    config_root.join(TOKEN_FILE)
}

pub type SharedAccessGate = Arc<AccessGate>;

#[cfg(test)]
mod tests {
    use super::*;

    fn request(path: &str, headers: &[(&str, &str)], peer: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder().uri(path);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let mut request = builder.body(Body::empty()).unwrap();
        if let Some(peer) = peer {
            request
                .extensions_mut()
                .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
        }
        request
    }

    #[test]
    fn a_loopback_binding_is_never_gated_and_a_lan_binding_is() {
        assert!(!AccessGate::with_token("127.0.0.1", "t").gated(AccessGateMode::Token));
        assert!(!AccessGate::with_token("localhost", "t").gated(AccessGateMode::Token));
        assert!(!AccessGate::with_token("::1", "t").gated(AccessGateMode::Token));
        assert!(AccessGate::with_token("0.0.0.0", "t").gated(AccessGateMode::Token));
        assert!(AccessGate::with_token("192.168.1.20", "t").gated(AccessGateMode::Warn));
        assert!(!AccessGate::with_token("0.0.0.0", "t").gated(AccessGateMode::Off));
    }

    #[test]
    fn what_a_browser_keeps_is_named_for_the_install_and_its_token() {
        let kept_for = AccessGate::with_token("0.0.0.0", "the-token").kept_for();
        // The same for every request to one install with one token, on
        // whatever address, so a restart or a move of address keeps it.
        assert_eq!(
            kept_for,
            AccessGate::with_token("127.0.0.1", "the-token").kept_for()
        );
        // Another install, or a token replaced, is another name.
        assert_ne!(
            kept_for,
            AccessGate::with_token("0.0.0.0", "another-token").kept_for()
        );
        // The name is not the token, nor holds it.
        assert!(!kept_for.unwrap().contains("the-token"));
        assert_eq!(AccessGate::open().kept_for(), None);
    }

    #[test]
    fn the_token_is_read_from_every_route_a_client_has() {
        let bearer = request("/api/topics", &[("authorization", "Bearer abc")], None);
        assert_eq!(presented_token(&bearer).as_deref(), Some("abc"));
        let header = request("/api/topics", &[("x-swage-token", "def")], None);
        assert_eq!(presented_token(&header).as_deref(), Some("def"));
        let cookie = request(
            "/api/topics",
            &[("cookie", "theme=dark; swage_token=ghi")],
            None,
        );
        assert_eq!(presented_token(&cookie).as_deref(), Some("ghi"));
        let query = request(
            "/api/conversations/x/ws?token=jkl",
            &[("upgrade", "websocket")],
            None,
        );
        assert_eq!(presented_token(&query).as_deref(), Some("jkl"));
        assert_eq!(presented_token(&request("/api/topics", &[], None)), None);
        // The query carries the token for a WebSocket only; a plain request
        // with a token in its URL presents nothing.
        assert_eq!(
            presented_token(&request("/api/topics?token=jkl", &[], None)),
            None
        );
    }

    #[test]
    fn an_ipv4_mapped_peer_on_a_dual_stack_binding_is_read_as_ipv4() {
        let wildcard = AccessGate::with_token("::", "t");
        assert!(peer_is_local(
            &wildcard,
            &request("/api/topics", &[], Some("[::ffff:127.0.0.1]:1"))
        ));
        assert!(!peer_is_local(
            &wildcard,
            &request("/api/topics", &[], Some("[::ffff:192.0.2.9]:1"))
        ));
    }

    /// An address of this machine's that is not loopback, where it has one.
    fn own_network_address() -> Option<IpAddr> {
        swage_provider::own_addresses::interface_addresses()
            .unwrap()
            .into_iter()
            .find(|address| address.is_ipv4() && !address.is_loopback())
    }

    /// The machine's own connection to the one bound address may arrive from
    /// another address it holds, as Docker's masquerading makes one to a
    /// bridge's address do.
    #[test]
    fn a_gateway_bound_to_one_address_takes_every_address_it_holds_as_its_own_machine() {
        // An address no machine holds: what the gate is bound to does not
        // decide whose the peer is.
        for bound in ["192.0.2.20", "::ffff:192.0.2.20", "[2001:db8::20]"] {
            let gate = AccessGate::with_token(bound, "t");
            let from =
                |peer: String| peer_is_local(&gate, &request("/api/topics", &[], Some(&peer)));
            assert!(from("127.0.0.1:1".into()), "{bound}");
            assert!(!from("192.0.2.30:1".into()), "{bound}");
            assert!(!from("[2001:db8::30]:1".into()), "{bound}");
            if let Some(own) = own_network_address() {
                assert!(from(format!("{own}:1")), "{bound} from {own}");
                assert!(from(format!("[::ffff:{own}]:1")), "{bound} from {own}");
            }
        }
        // Bound to every address the machine has loopback, and its network
        // address is asked for the token as any other.
        if let Some(own) = own_network_address() {
            let wildcard = AccessGate::with_token("0.0.0.0", "t");
            let peer = format!("{own}:1");
            assert!(!peer_is_local(
                &wildcard,
                &request("/api/topics", &[], Some(&peer))
            ));
        }
    }

    #[test]
    fn a_gate_admits_only_its_own_token() {
        let gate = AccessGate::with_token("0.0.0.0", "secret-token");
        assert!(gate.admits(Some("secret-token")));
        assert!(!gate.admits(Some("secret-tokeN")));
        assert!(!gate.admits(Some("")));
        assert!(!gate.admits(None));
        assert!(!AccessGate::open().admits(Some("anything")));
    }

    #[test]
    fn a_pairing_code_is_redeemed_once_for_the_token() {
        let gate = AccessGate::with_token("0.0.0.0", "secret-token");
        let issued = gate.issue_pairing_code();
        assert_eq!(issued.pairing_code.len(), 9, "{}", issued.pairing_code);
        assert_eq!(
            gate.redeem_pairing_code(&issued.pairing_code).unwrap(),
            "secret-token"
        );
        let again = gate.redeem_pairing_code(&issued.pairing_code).unwrap_err();
        assert!(again.message().contains("already been used"));
        let unknown = gate.redeem_pairing_code("0000-0000").unwrap_err();
        assert!(unknown.message().contains("not found"));
    }

    #[test]
    fn a_few_wrong_codes_spend_every_outstanding_code() {
        let gate = AccessGate::with_token("0.0.0.0", "secret-token");
        let issued = gate.issue_pairing_code();
        let wrong = if issued.pairing_code == "0000-0000" {
            "0000-0001"
        } else {
            "0000-0000"
        };
        for _ in 1..WRONG_PAIRING_CODES_ALLOWED {
            assert!(gate.redeem_pairing_code(wrong).is_err());
        }
        let spent = gate.redeem_pairing_code(wrong).unwrap_err();
        assert!(
            spent.message().contains("issue a new one"),
            "{}",
            spent.message()
        );
        assert!(gate.redeem_pairing_code(&issued.pairing_code).is_err());

        // A code issued afterwards starts the count again and redeems.
        let fresh = gate.issue_pairing_code();
        for _ in 1..WRONG_PAIRING_CODES_ALLOWED {
            assert!(gate.redeem_pairing_code(wrong).is_err());
        }
        if fresh.pairing_code != wrong {
            assert_eq!(
                gate.redeem_pairing_code(&fresh.pairing_code).unwrap(),
                "secret-token"
            );
        }
    }

    #[test]
    fn the_token_file_is_created_once_and_read_back() {
        let root = tempfile::tempdir().unwrap();
        let first = AccessGate::for_binding(root.path(), "0.0.0.0").unwrap();
        let second = AccessGate::for_binding(root.path(), "0.0.0.0").unwrap();
        assert_eq!(first.token, second.token);
        assert_eq!(first.token.as_ref().unwrap().len(), 64);
        let written = std::fs::read_to_string(root.path().join(TOKEN_FILE)).unwrap();
        assert_eq!(written.trim(), first.token.as_deref().unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(root.path().join(TOKEN_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
