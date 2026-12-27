//! What a plugin's provider wrapper is handed of a call to a provider's
//! endpoint, and what it answers.
//!
//! A provider wrapper stands around the calls the gateway makes to its
//! providers' endpoints. The script supplies two handlers with
//! `swage.provide.providerWrapper(name, { request, reply })`:
//!
//! - `request` is handed each request once it is built and before anything
//!   is sent ([`ProviderCallRequest`]), and answers a [`RequestDecision`]:
//!   send it as built, send other bytes in its place, or stop the call with
//!   a reason the conversation shows. With the request it is handed the
//!   connection the request leaves on if it is let go ([`PeerConnection`]),
//!   and what the endpoint published of itself at each path the package
//!   declared ([`ProviderEvidence`]).
//! - `reply`, which a wrapper may leave out, is handed the reply in parts
//!   as it arrives, before the gateway reads any of it
//!   ([`ProviderCallReply`]), and answers a [`ReplyDecision`] for each part.
//!   Every call it was handed a request of ends in one last part: `end`
//!   when the reply was read to its end, `unfinished` otherwise.
//!
//! The decisions use the words a hook's answer does: `continue`, `rewrite`
//! and `veto`.
//!
//! The address, the credential and the sending stay the gateway's. A wrapper
//! is told where a request goes and cannot send it elsewhere, and the
//! provider's credential is never among what it is handed. A secret of its
//! own reaches it as any plugin's does, through `swage.readSecret` under a
//! recorded grant.
//!
//! The network stays the gateway's too. The gateway opens the connection
//! before the handler is asked, reads over it what the package declared, and
//! sends a request the wrapper lets go on that connection and no other. A
//! handler therefore decides with the peer and its evidence in hand, and
//! asks the gateway for nothing while it decides.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

/// Bytes as they cross an isolate's door, which carries JSON alone: as
/// `{ "text": … }` where they are UTF-8, and as `{ "base64": … }` (standard
/// alphabet, padded) where they are not. A wrapper may answer in either
/// form, whichever it was handed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum CallBytes {
    Text(String),
    Base64(String),
}

/// What the gateway is asking the provider to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum ProviderCallPurpose {
    /// Read a page of the provider's model listing.
    Listing,
    /// Count the input tokens in a prompt without generating a response.
    CountTokens,
    /// Generate a model response, streamed or whole.
    Round,
    /// Transcribe audio or synthesise speech.
    Speech,
}

/// A request the gateway is about to send to a provider's endpoint: what
/// the wrapper's `request` handler receives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ProviderCallRequest {
    /// Names this call. Every part of the call's reply carries the same
    /// value, so a wrapper that keeps something between the request and its
    /// reply keeps it under this.
    pub call_id: Uuid,
    pub purpose: ProviderCallPurpose,
    /// The provider the request is for, by its configured id: the key it
    /// has under `providers` in `config.toml`, which Settings shows beside
    /// its name.
    pub provider: String,
    /// The HTTP method, in upper case.
    pub method: String,
    /// The endpoint origin as a URL that ends in `/`: the scheme, the host,
    /// and the port where it is not the scheme's own, as
    /// `https://api.example.com/` or `http://127.0.0.1:8080/`. The path,
    /// query, user information and fragment are withheld.
    pub url: String,
    /// The request's headers as the gateway built them, by lower-case name,
    /// without any that carries the provider's credential. A header that
    /// appears more than once is handed once, its values joined with `, `
    /// in the order they appear. A value that is not text is left out.
    pub headers: BTreeMap<String, String>,
    /// The request body with known transport credential values masked.
    pub body: CallBytes,
    /// The session the call serves, where it serves one.
    pub session_id: Option<Uuid>,
    /// The turn the call serves, where it serves one.
    pub turn_id: Option<Uuid>,
    /// The connection the gateway has open to the endpoint. The request
    /// leaves on it if every wrapper lets it go, and on no other.
    pub connection: PeerConnection,
    /// What the endpoint published of itself, under the name the package's
    /// manifest gives each source it declares for this wrapper. Every
    /// declared source is here: a call whose evidence could not be read is
    /// stopped before the handler is asked.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub evidence: BTreeMap<String, ProviderEvidence>,
}

/// The connection a request is about to leave on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct PeerConnection {
    /// The IP address and port the connection was made to, as
    /// `203.0.113.7:443` or `[2001:db8::7]:443`.
    pub address: String,
    /// The TLS session the connection runs in. Absent where the endpoint's
    /// address is plain `http`: nothing then vouches for who the peer is,
    /// and `address` is all there is to go by.
    pub tls: Option<TlsSession>,
}

/// The TLS session of a connection, as it stood once the handshake ended
/// and the peer's certificate had been verified against the machine's
/// certificate store for the endpoint's host name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct TlsSession {
    /// The protocol version.
    pub version: TlsVersion,
    /// The key exchange group, by its name in IANA's TLS Supported Groups
    /// registry, such as `X25519MLKEM768` or `secp384r1`. Absent where an
    /// older server exchanged keys with RSA or in a finite field of its own,
    /// neither of which the registry names.
    pub group: Option<String>,
    /// The cipher suite, by its name in IANA's TLS Cipher Suites registry,
    /// such as `TLS_AES_256_GCM_SHA384`.
    pub cipher_suite: String,
    /// The certificates the peer presented, its own first, each as the
    /// base64 (standard alphabet, padded) of its DER encoding.
    pub certificates: Vec<String>,
    /// The SHA-384 digest of the SubjectPublicKeyInfo of the peer's own
    /// certificate, DER encoded, in lower-case hexadecimal: the peer's
    /// public key, whichever certificate carries it.
    pub public_key_sha384: String,
    /// Keying material exported from the session, known to both ends of
    /// this connection and to no other: the 32 bytes RFC 9266 defines as
    /// the `tls-exporter` channel binding (label
    /// `EXPORTER-Channel-Binding`, empty context), in lower-case
    /// hexadecimal. Absent before TLS 1.3, where the binding is not sound
    /// without an extension the gateway cannot confirm was negotiated.
    pub exporter: Option<String>,
}

/// A TLS protocol version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub enum TlsVersion {
    #[serde(rename = "1.0")]
    Tls10,
    #[serde(rename = "1.1")]
    Tls11,
    #[serde(rename = "1.2")]
    Tls12,
    #[serde(rename = "1.3")]
    Tls13,
}

/// What an endpoint answered when the gateway read one declared path from
/// it: a `GET` carrying no credential and no part of any request, sent over
/// a connection to the endpoint whose peer is the one `connection` names.
///
/// The gateway keeps an answer for as long as the declaration allows and
/// hands the kept copy to later calls that reach the same peer — the same
/// public key over TLS, the same address without it — so most calls wait
/// for no read. A source declared with no keeping is read afresh, on the
/// connection the request is about to leave on, for every call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct ProviderEvidence {
    /// The path read, with its query, as the manifest declares it.
    pub path: String,
    /// The status the endpoint answered with. An endpoint that publishes
    /// nothing at the path says so here; the answer is handed on whatever
    /// its status.
    pub status: u16,
    /// The answer's headers, by lower-case name, a repeated header's values
    /// joined with `, `. A value that is not text is left out.
    pub headers: BTreeMap<String, String>,
    /// The answer's body.
    pub body: CallBytes,
    /// How long before the handler was entered the gateway read the
    /// answer, in whole seconds. An answer read for this call is older than
    /// zero where reading the call's other evidence, or waiting for the
    /// wrapper to be free, took a second or more. A kept answer that
    /// outlives its declaration while the rest are read is read again,
    /// once. It can still be handed on older than its declaration allows
    /// where the call's reads take longer than that, or where the wrapper
    /// is busy with another call once the evidence is gathered.
    #[ts(type = "number")]
    pub age_seconds: u64,
}

/// What the `request` handler answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum RequestDecision {
    /// Send the request as built.
    Continue,
    /// Send the request with what the wrapper returns in place of what it
    /// was handed. The method and the address are not the wrapper's to
    /// change.
    Rewrite {
        /// The bytes to send as the body. Omitting the body or returning its
        /// visible bytes unchanged sends the original. A change to a masked
        /// body stops the call before sending.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional = nullable)]
        body: Option<CallBytes>,
        /// Headers to set on the request, each replacing any the request
        /// already has under that name. Setting a credential, routing,
        /// connection, framing or masked header stops the call before sending.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        #[ts(optional, as = "Option<_>")]
        headers: BTreeMap<String, String>,
    },
    /// Send nothing. The call ends with `reason`, which is shown where the
    /// call's failure is shown and kept in the record.
    Veto { reason: String },
}

/// One part of a reply in reading order. The head comes first, followed
/// by body parts from the endpoint or preceding wrapper, then the end.
/// A call that ends early while the gateway is serving delivers `unfinished`
/// to any live handler that still needs its terminal part; nothing is
/// delivered once the gateway is shutting down.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReplyPart {
    /// The reply's status and headers, by lower-case name, a repeated
    /// header's values joined with `, ` as a request's are. A value that is
    /// not text is left out.
    Head {
        status: u16,
        headers: BTreeMap<String, String>,
    },
    /// The next bytes of the body. A reply that streams arrives as many of
    /// these. Known transport credential values are masked, including
    /// across network chunks.
    Body { bytes: CallBytes },
    /// The body has ended.
    End,
    /// The call ended before its reply was read to the end: the request
    /// could not be sent or a wrapper stopped it, the reply
    /// failed or was stopped, or whoever made the call went away. Nothing
    /// more of the call arrives, and the answer is not read. It reaches a
    /// wrapper only in the program that handled the call's request, and not
    /// once the gateway is shutting down.
    Unfinished,
}

/// One part of the reply to the call `call_id` names: what the wrapper's
/// `reply` handler receives, before the gateway reads the part.
///
/// The parts of several calls may arrive interleaved. What a wrapper keeps
/// between parts is its script's own, under `call_id`; an isolate that
/// started afresh part-way through a reply holds none of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct ProviderCallReply {
    pub call_id: Uuid,
    pub part: ReplyPart,
}

/// What the `reply` handler answers for one part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReplyDecision {
    /// The gateway reads the original part, including any masked bytes.
    Continue,
    /// The gateway reads `bytes` in place of the part's own, at this point
    /// in the body. A wrapper that needs more of the reply before it can
    /// hand any on answers with empty bytes and hands on what it held when
    /// a later part, or the end, arrives. Answered to the head, the bytes
    /// come before the body's first. A change to a masked body part stops
    /// the call. Returning its visible bytes unchanged passes the original.
    Rewrite { bytes: CallBytes },
    /// The gateway reads no more of the reply. The call ends with `reason`,
    /// as a request stopped before it was sent does.
    Veto { reason: String },
}

#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct PluginProviderCallSurface {
    /// Passed to the wrapper's `request` handler.
    request: ProviderCallRequest,
    /// Returned by the wrapper's `request` handler.
    request_decision: RequestDecision,
    /// Passed to the wrapper's `reply` handler, once for each part.
    reply: ProviderCallReply,
    /// Returned by the wrapper's `reply` handler.
    reply_decision: ReplyDecision,
}
