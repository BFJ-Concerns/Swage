//! The TLS session a held connection runs in, and how it is described to a
//! wrapper.
//!
//! The session is negotiated as a `reqwest` client negotiates its own: with
//! the process-wide crypto provider where one is installed (the gateway
//! installs Swage's before anything else runs), and the peer verified by
//! the platform verifier against the machine's certificate store and any
//! roots [`PeerTrust`] adds.
//!
//! Two things differ, each for what a wrapper is told:
//!
//! - No session is resumed. A resumed session's peer proves only that it
//!   holds a ticket an earlier session issued, not the key its certificate
//!   names, so every handshake here is a full one and the peer proves its
//!   key in it. Nothing is remembered between connections either, so no
//!   group chosen by one peer shapes what the next is offered.
//! - HTTP/1.1 is the one protocol offered, since the request is read on it.

use std::fmt::Write as _;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use base64::Engine as _;
use rustls::client::Resumption;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{CipherSuite, ClientConfig, NamedGroup, ProtocolVersion};
use sha2::{Digest as _, Sha384};
use swage_protocol::plugin::provider_call::{TlsSession, TlsVersion};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

use super::PeerTrust;

/// The label RFC 9266 gives the `tls-exporter` channel binding.
const CHANNEL_BINDING_LABEL: &[u8] = b"EXPORTER-Channel-Binding";

/// The length RFC 9266 gives the `tls-exporter` channel binding.
const CHANNEL_BINDING_LENGTH: usize = 32;

/// The configuration each [`PeerTrust`] was first asked for with, kept so
/// that the machine's certificate store is loaded once and not for every
/// call.
type KeptConfigs = Mutex<Vec<(PeerTrust, Arc<ClientConfig>)>>;

static CONFIGS: LazyLock<KeptConfigs> = LazyLock::new(|| Mutex::new(Vec::new()));

/// The client configuration a peer verified as `trust` says is reached
/// with, or why this machine cannot verify one.
pub(super) fn client_config(trust: &PeerTrust) -> Result<Arc<ClientConfig>, String> {
    let mut configs = CONFIGS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, config)) = configs.iter().find(|(kept, _)| kept == trust) {
        return Ok(Arc::clone(config));
    }
    let config = Arc::new(build(trust)?);
    configs.push((trust.clone(), Arc::clone(&config)));
    Ok(config)
}

fn build(trust: &PeerTrust) -> Result<ClientConfig, String> {
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));
    let cannot_verify =
        |error: &dyn std::fmt::Display| format!("cannot verify its peer on this machine: {error}");
    let verifier = if trust.extra_roots.is_empty() {
        rustls_platform_verifier::Verifier::new(Arc::clone(&provider))
    } else {
        rustls_platform_verifier::Verifier::new_with_extra_roots(
            trust
                .extra_roots
                .iter()
                .map(|root| CertificateDer::from(root.to_vec())),
            Arc::clone(&provider),
        )
    }
    .map_err(|error| cannot_verify(&error))?;
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| cannot_verify(&error))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.resumption = Resumption::disabled();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// Secure `stream` to `host` under `config`, and describe the session.
pub(super) async fn handshake(
    config: Arc<ClientConfig>,
    host: &str,
    stream: TcpStream,
) -> Result<(TlsStream<TcpStream>, TlsSession), String> {
    let name = ServerName::try_from(host.to_owned())
        .map_err(|error| format!("'{host}' is not a name a peer can be verified for: {error}"))?;
    let stream = tokio_rustls::TlsConnector::from(config)
        .connect(name, stream)
        .await
        .map_err(|error| error.to_string())?;
    let session = describe(stream.get_ref().1)?;
    Ok((stream, session))
}

/// The session `connection` runs in, as a wrapper is told of it.
fn describe(connection: &rustls::ClientConnection) -> Result<TlsSession, String> {
    let undescribed = |what: &str| format!("its session could not be described: {what}");
    let version = match connection.protocol_version() {
        Some(ProtocolVersion::TLSv1_3) => TlsVersion::Tls13,
        Some(ProtocolVersion::TLSv1_2) => TlsVersion::Tls12,
        _ => {
            return Err(undescribed(
                "it runs a protocol version Swage does not name",
            ));
        }
    };
    let group = connection
        .negotiated_key_exchange_group()
        .ok_or_else(|| undescribed("no key exchange group was negotiated"))?
        .name();
    let suite = connection
        .negotiated_cipher_suite()
        .ok_or_else(|| undescribed("no cipher suite was negotiated"))?
        .suite();
    let certificates = connection
        .peer_certificates()
        .filter(|chain| !chain.is_empty())
        .ok_or_else(|| undescribed("the peer presented no certificate"))?;
    let own = webpki::EndEntityCert::try_from(&certificates[0])
        .map_err(|error| undescribed(&format!("its certificate cannot be read: {error}")))?;
    let exporter = match version {
        TlsVersion::Tls13 => Some(lower_hex(
            &connection
                .export_keying_material(
                    [0_u8; CHANNEL_BINDING_LENGTH],
                    CHANNEL_BINDING_LABEL,
                    Some(&[]),
                )
                .map_err(|error| undescribed(&error.to_string()))?,
        )),
        TlsVersion::Tls12 => None,
    };
    Ok(TlsSession {
        version,
        group: group_name(group),
        cipher_suite: suite_name(suite),
        certificates: certificates
            .iter()
            .map(|certificate| base64::engine::general_purpose::STANDARD.encode(certificate))
            .collect(),
        public_key_sha384: lower_hex(&Sha384::digest(own.subject_public_key_info().as_ref())),
        exporter,
    })
}

/// `group` by its name in IANA's TLS Supported Groups registry, or its code
/// point in hexadecimal where Swage knows no name for it.
pub(super) fn group_name(group: NamedGroup) -> String {
    let named = match group {
        NamedGroup::secp256r1 => "secp256r1",
        NamedGroup::secp384r1 => "secp384r1",
        NamedGroup::secp521r1 => "secp521r1",
        NamedGroup::X25519 => "x25519",
        NamedGroup::X448 => "x448",
        NamedGroup::FFDHE2048 => "ffdhe2048",
        NamedGroup::FFDHE3072 => "ffdhe3072",
        NamedGroup::FFDHE4096 => "ffdhe4096",
        NamedGroup::FFDHE6144 => "ffdhe6144",
        NamedGroup::FFDHE8192 => "ffdhe8192",
        NamedGroup::MLKEM512 => "MLKEM512",
        NamedGroup::MLKEM768 => "MLKEM768",
        NamedGroup::MLKEM1024 => "MLKEM1024",
        NamedGroup::secp256r1MLKEM768 => "SecP256r1MLKEM768",
        NamedGroup::X25519MLKEM768 => "X25519MLKEM768",
        other => return format!("0x{:04x}", u16::from(other)),
    };
    named.to_owned()
}

/// `suite` by its name in IANA's TLS Cipher Suites registry, or its code
/// point in hexadecimal where Swage knows no name for it. rustls names the
/// TLS 1.3 suites `TLS13_…` where the registry names them `TLS_…`, and the
/// TLS 1.2 ones as the registry does.
fn suite_name(suite: CipherSuite) -> String {
    match suite.as_str() {
        Some(name) => match name.strip_prefix("TLS13_") {
            Some(rest) => format!("TLS_{rest}"),
            None => name.to_owned(),
        },
        None => format!("0x{:04x}", u16::from(suite)),
    }
}

pub(super) fn lower_hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_and_suites_take_the_names_iana_registers() {
        assert_eq!(group_name(NamedGroup::X25519MLKEM768), "X25519MLKEM768");
        assert_eq!(
            group_name(NamedGroup::secp256r1MLKEM768),
            "SecP256r1MLKEM768"
        );
        assert_eq!(group_name(NamedGroup::X25519), "x25519");
        assert_eq!(group_name(NamedGroup::secp384r1), "secp384r1");
        assert_eq!(group_name(NamedGroup::Unknown(0x11ed)), "0x11ed");
        assert_eq!(
            suite_name(CipherSuite::TLS13_AES_256_GCM_SHA384),
            "TLS_AES_256_GCM_SHA384"
        );
        assert_eq!(
            suite_name(CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384),
            "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384"
        );
        assert_eq!(suite_name(CipherSuite::Unknown(0x13ff)), "0x13ff");
    }
}
