//! The TLS session a held connection runs in, and how it is described to a
//! wrapper.
//!
//! The connection is secured as every outbound client's is
//! (`swage_outbound_tls::Connector`): the strongest session the peer has, or
//! an older one with a server that has nothing newer, and the peer verified
//! against the machine's certificate store and any roots [`PeerTrust`] adds.
//!
//! Two things are set here, each for what a wrapper is told:
//!
//! - No session is resumed. A resumed session's peer proves only that it
//!   holds a ticket an earlier session issued, not the key its certificate
//!   names, so every handshake here is a full one and the peer proves its
//!   key in it. Nothing is remembered between connections either.
//! - HTTP/1.1 is the one protocol offered, since the request is read on it.

use std::fmt::Write as _;
use std::sync::{LazyLock, Mutex, PoisonError};

use base64::Engine as _;
use rustls::pki_types::CertificateDer;
use rustls::{CipherSuite, NamedGroup, ProtocolVersion};
use sha2::{Digest as _, Sha384};
use swage_outbound_tls::{Connection, Connector, OldStream, Version};
use swage_protocol::plugin::provider_call::{TlsSession, TlsVersion};

use super::PeerTrust;

/// The label RFC 9266 gives the `tls-exporter` channel binding.
const CHANNEL_BINDING_LABEL: &str = "EXPORTER-Channel-Binding";

/// The length RFC 9266 gives the `tls-exporter` channel binding.
const CHANNEL_BINDING_LENGTH: usize = 32;

/// The connector each [`PeerTrust`] was first asked for with, kept so that
/// the machine's certificate store is loaded once and not for every call.
static CONNECTORS: LazyLock<Mutex<Vec<(PeerTrust, Connector)>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

/// What secures a connection to a peer verified as `trust` says, or why this
/// machine cannot verify one.
pub(super) fn connector(trust: &PeerTrust) -> Result<Connector, String> {
    let mut connectors = CONNECTORS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, connector)) = connectors.iter().find(|(kept, _)| kept == trust) {
        return Ok(connector.clone());
    }
    let connector = Connector::new(trust)
        .map_err(|error| error.to_string())?
        .resuming_nothing()
        .speaking(&[b"http/1.1"]);
    connectors.push((trust.clone(), connector.clone()));
    Ok(connector)
}

/// The session `connection` runs in, as a wrapper is told of it.
pub(super) fn describe<S>(connection: &Connection<S>) -> Result<TlsSession, String> {
    match connection {
        Connection::Current(stream) => describe_current(stream.get_ref().1),
        Connection::Old(stream) => describe_old(stream),
    }
    .map_err(|what| format!("its session could not be described: {what}"))
}

fn describe_current(connection: &rustls::ClientConnection) -> Result<TlsSession, String> {
    let version = match connection.protocol_version() {
        Some(ProtocolVersion::TLSv1_3) => TlsVersion::Tls13,
        Some(ProtocolVersion::TLSv1_2) => TlsVersion::Tls12,
        _ => return Err("it runs a protocol version Swage does not name".to_owned()),
    };
    let group = connection
        .negotiated_key_exchange_group()
        .ok_or("no key exchange group was negotiated")?
        .name();
    let suite = connection
        .negotiated_cipher_suite()
        .ok_or("no cipher suite was negotiated")?
        .suite();
    let certificates = connection
        .peer_certificates()
        .filter(|chain| !chain.is_empty())
        .ok_or("the peer presented no certificate")?;
    let own = webpki::EndEntityCert::try_from(&certificates[0])
        .map_err(|error| format!("its certificate cannot be read: {error}"))?;
    let exporter = match version {
        TlsVersion::Tls13 => {
            let binding = [0_u8; CHANNEL_BINDING_LENGTH];
            let binding = connection
                .export_keying_material(binding, CHANNEL_BINDING_LABEL.as_bytes(), Some(&[]))
                .map_err(|error| error.to_string())?;
            Some(lower_hex(&binding))
        }
        _ => None,
    };
    Ok(TlsSession {
        version,
        group: Some(group_name(group)),
        cipher_suite: suite_name(suite),
        certificates: in_base64(certificates),
        public_key_sha384: lower_hex(&Sha384::digest(own.subject_public_key_info().as_ref())),
        exporter,
    })
}

fn describe_old<S>(stream: &OldStream<S>) -> Result<TlsSession, String> {
    let session = stream.session();
    let exporter = match session.version {
        Version::Tls13 => {
            let mut binding = [0_u8; CHANNEL_BINDING_LENGTH];
            stream
                .export_keying_material(&mut binding, CHANNEL_BINDING_LABEL, &[])
                .map_err(|error| error.to_string())?;
            Some(lower_hex(&binding))
        }
        _ => None,
    };
    Ok(TlsSession {
        version: match session.version {
            Version::Tls10 => TlsVersion::Tls10,
            Version::Tls11 => TlsVersion::Tls11,
            Version::Tls12 => TlsVersion::Tls12,
            Version::Tls13 => TlsVersion::Tls13,
        },
        group: session.group.map(group_name),
        cipher_suite: session.cipher_suite.to_owned(),
        certificates: in_base64(&session.certificates),
        public_key_sha384: lower_hex(&Sha384::digest(&session.public_key_info)),
        exporter,
    })
}

fn in_base64(certificates: &[CertificateDer<'_>]) -> Vec<String> {
    certificates
        .iter()
        .map(|certificate| base64::engine::general_purpose::STANDARD.encode(certificate))
        .collect()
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
