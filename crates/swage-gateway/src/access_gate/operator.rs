//! Caller authority for gateway operations reserved to the person.
//!
//! A sandbox shares the host network. A peer address can admit a request,
//! but a mutation needs proof that the caller holds the person's pairing.
//! For a WebSocket command, the proof belongs to the connection that
//! presented the credential at upgrade. A person-only mutation requires
//! it before changing state or recording an operator action.
//!
//! Pairing requires a fresh installation secret in durable operator-only
//! storage.
//! The local CLI reads it for the installation's own gateway. This lets
//! the CLI issue a code before any client has paired. Redemption gives
//! the UI or CLI its credential in the existing pairing exchange. The
//! client remembers it for that gateway and presents it by header or cookie.
//! Both the bootstrap file and remembered credentials must stay outside tool
//! reach, even under an explicit data-root grant. Commands and agent-driven
//! browsers run without the operator's headers, cookie store or profile.
//! A token issued on peer address alone proves only ordinary admission.
//!
//! The extractor requires a verifier installed by startup as an axum
//! `Extension` on the router. Pairing redemption and the verifier must
//! use the same protected credential. Keep it out of URLs and logs.

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use sha2::{Digest, Sha256};
use swage_protocol::client::error::ErrorCode;

use super::{constant_time_eq, header_token};
use crate::error::ApiError;

/// The verifier of the operator's paired credential. Request handlers only
/// need the digest. The credential itself belongs to pairing and its clients.
#[derive(Clone)]
pub struct OperatorPairing([u8; 32]);

impl OperatorPairing {
    /// Build the router's verifier from the protected installation credential.
    pub fn for_credential(credential: &str) -> Self {
        Self(Sha256::digest(credential.as_bytes()).into())
    }

    fn verify(&self, token: &str) -> Option<OperatorAuthority> {
        let digest = Sha256::digest(token.as_bytes());
        constant_time_eq(&self.0, &digest).then_some(OperatorAuthority(()))
    }
}

/// Proof for this caller. A mutation takes it as an argument so that every
/// transport reaching the mutation must supply the same evidence.
pub struct OperatorAuthority(());

impl<S: Send + Sync> FromRequestParts<S> for OperatorAuthority {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let pairing = parts
            .extensions
            .get::<OperatorPairing>()
            .ok_or_else(|| ApiError::internal("operator pairing has not been configured".into()))?;
        header_token(&parts.headers)
            .filter(|token| !token.is_empty())
            .and_then(|token| pairing.verify(token))
            .ok_or_else(|| {
                ApiError::new(
                    ErrorCode::Unauthorised,
                    "pair this operator client to continue",
                )
            })
    }
}

#[cfg(test)]
pub(crate) fn paired_operator() -> OperatorAuthority {
    let token = "fixture operator credential";
    OperatorPairing::for_credential(token)
        .verify(token)
        .expect("paired fixture client")
}
