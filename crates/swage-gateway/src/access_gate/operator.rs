//! Caller authority for gateway operations reserved to the person.
//!
//! A sandbox shares the host network. A peer address can admit a request,
//! but a mutation needs proof that the caller holds the person's pairing.
//! For a WebSocket command, the proof belongs to the connection that
//! presented the credential at upgrade. A person-only mutation requires
//! it before changing state or recording an operator action.
//!
//! Admission and operator proof use distinct credentials. Only the explicit
//! operator header can create authority for HTTP requests. See the client
//! custody module for how the launcher protects paired credentials.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{FromRequestParts, OptionalFromRequestParts};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Request, header};
use sha2::{Digest, Sha256};
use swage_protocol::client::error::ErrorCode;
use uuid::Uuid;

use super::constant_time_eq;
use crate::error::ApiError;

/// The verifier of the operator's paired credential. Request handlers only
/// need the digest. The credential itself belongs to pairing and its clients.
#[derive(Clone)]
pub struct OperatorPairing {
    digest: [u8; 32],
    tickets: Arc<Mutex<HashMap<[u8; 32], UpgradeTicket>>>,
}

struct UpgradeTicket {
    origin: String,
    session: Uuid,
    expires: Instant,
}

const TICKET_LIFETIME: Duration = Duration::from_secs(20);
const TICKET_LIMIT: usize = 256;
const TICKET_PREFIX: &str = "swage.operator.";
pub(crate) const SOCKET_PROTOCOL: &str = "swage";

/// A credential for paired clients, derived separately from Unix bootstrap.
pub(crate) fn paired_credential(bootstrap: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"swage paired operator credential v1\0");
    hash.update(bootstrap.as_bytes());
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

impl OperatorPairing {
    /// Build the router's verifier from the protected installation credential.
    pub fn for_credential(credential: &str) -> Self {
        Self {
            digest: Sha256::digest(credential.as_bytes()).into(),
            tickets: Arc::default(),
        }
    }

    fn verify(&self, token: &str) -> Option<OperatorAuthority> {
        let digest = Sha256::digest(token.as_bytes());
        constant_time_eq(&self.digest, &digest).then_some(OperatorAuthority("operator_http"))
    }

    pub(crate) fn admits<B>(request: &Request<B>) -> bool {
        request.extensions().get::<Self>().is_some_and(|pairing| {
            pairing.presented(request.headers()).is_some() || pairing.admits_socket(request)
        })
    }

    fn presented(&self, headers: &HeaderMap) -> Option<OperatorAuthority> {
        let credential = headers
            .get(swage_client::pairing::operator::HEADER)?
            .to_str()
            .ok()?;
        self.verify(credential)
    }

    pub(crate) fn issue_ticket(
        &self,
        _operator: &OperatorAuthority,
        origin: &str,
        session: Uuid,
    ) -> Result<String, ApiError> {
        let mut tickets = self
            .tickets
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let now = Instant::now();
        tickets.retain(|_, ticket| ticket.expires > now);
        if tickets.len() >= TICKET_LIMIT {
            return Err(ApiError::conflict(
                "too many outstanding socket tickets".into(),
            ));
        }
        let ticket = super::random_hex(32);
        tickets.insert(
            Sha256::digest(ticket.as_bytes()).into(),
            UpgradeTicket {
                origin: origin.to_owned(),
                session,
                expires: now + TICKET_LIFETIME,
            },
        );
        Ok(format!("{TICKET_PREFIX}{ticket}"))
    }

    fn admits_socket<B>(&self, request: &Request<B>) -> bool {
        if !request
            .headers()
            .get(header::UPGRADE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
        {
            return false;
        }
        let Some(session) = request
            .uri()
            .path()
            .strip_prefix("/api/conversations/")
            .and_then(|path| path.strip_suffix("/ws"))
            .and_then(|id| id.parse().ok())
        else {
            return false;
        };
        let Some((key, origin)) = ticket_binding(request.headers()) else {
            return false;
        };
        let tickets = self
            .tickets
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        tickets
            .get(&key)
            .is_some_and(|ticket| ticket.matches(origin, session))
    }

    pub(crate) fn consume_ticket(
        &self,
        headers: &HeaderMap,
        session: Uuid,
    ) -> Option<OperatorAuthority> {
        let (key, origin) = ticket_binding(headers)?;
        let mut tickets = self
            .tickets
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if tickets.get(&key)?.matches(origin, session) {
            tickets.remove(&key)?;
            Some(OperatorAuthority("operator_websocket"))
        } else {
            None
        }
    }
}

impl UpgradeTicket {
    fn matches(&self, origin: &str, session: Uuid) -> bool {
        self.session == session && self.origin == origin && self.expires > Instant::now()
    }
}

fn ticket_binding(headers: &HeaderMap) -> Option<([u8; 32], &str)> {
    let origin = headers.get(header::ORIGIN)?.to_str().ok()?;
    let ticket = headers
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .find_map(|protocol| protocol.trim().strip_prefix(TICKET_PREFIX))?;
    Some((Sha256::digest(ticket.as_bytes()).into(), origin))
}

/// Proof for this caller. A mutation takes it as an argument so that every
/// transport reaching the mutation must supply the same evidence.
pub struct OperatorAuthority(&'static str);

impl OperatorAuthority {
    pub(crate) fn for_websocket(self) -> Self {
        Self("operator_websocket")
    }

    pub(crate) fn audit_source(&self) -> &'static str {
        self.0
    }

    pub(crate) fn require(authority: Option<&Self>) -> Result<&Self, ApiError> {
        authority.ok_or_else(Self::unpaired)
    }

    fn unpaired() -> ApiError {
        ApiError::new(
            ErrorCode::Unauthorised,
            "pair this operator client to continue",
        )
    }

    fn presented(parts: &Parts) -> Option<Self> {
        parts
            .extensions
            .get::<OperatorPairing>()?
            .presented(&parts.headers)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for OperatorAuthority {
    type Rejection = ApiError;

    fn from_request_parts(
        parts: &mut Parts,
        _: &S,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        std::future::ready(Self::presented(parts).ok_or_else(Self::unpaired))
    }
}

impl<S: Send + Sync> OptionalFromRequestParts<S> for OperatorAuthority {
    type Rejection = ApiError;

    fn from_request_parts(
        parts: &mut Parts,
        _: &S,
    ) -> impl Future<Output = Result<Option<Self>, Self::Rejection>> + Send {
        std::future::ready(Ok(Self::presented(parts)))
    }
}

#[cfg(test)]
pub(crate) fn paired_operator() -> OperatorAuthority {
    let token = "fixture operator credential";
    OperatorPairing::for_credential(token)
        .verify(token)
        .expect("paired fixture client")
}

#[cfg(test)]
mod tests {
    use super::*;
    const ORIGIN: &str = "http://localhost:3000";

    #[test]
    fn ordinary_admission_carries_no_operator_proof() {
        let operator_token = paired_credential("fixture bootstrap");
        assert_ne!(operator_token, "fixture bootstrap");
        let pairing = OperatorPairing::for_credential(&operator_token);
        let mut request = Request::builder()
            .header(super::super::TOKEN_HEADER, &operator_token)
            .header(header::COOKIE, format!("swage_token={operator_token}"))
            .body(())
            .unwrap();
        request.extensions_mut().insert(pairing);
        assert!(!OperatorPairing::admits(&request));
        request.headers_mut().insert(
            swage_client::pairing::operator::HEADER,
            operator_token.parse().unwrap(),
        );
        assert!(OperatorPairing::admits(&request));
    }

    #[test]
    fn a_socket_ticket_is_origin_and_session_bound_and_single_use() {
        let pairing = OperatorPairing::for_credential("fixture browser credential");
        let session = Uuid::new_v4();
        let protocol = pairing
            .issue_ticket(&paired_operator(), ORIGIN, session)
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            format!("{SOCKET_PROTOCOL}, {protocol}").parse().unwrap(),
        );
        headers.insert(header::ORIGIN, "http://localhost:4000".parse().unwrap());
        assert!(pairing.consume_ticket(&headers, session).is_none());
        headers.insert(header::ORIGIN, ORIGIN.parse().unwrap());
        assert!(pairing.consume_ticket(&headers, Uuid::new_v4()).is_none());
        assert!(pairing.consume_ticket(&headers, session).is_some());
        assert!(pairing.consume_ticket(&headers, session).is_none());
    }
}
