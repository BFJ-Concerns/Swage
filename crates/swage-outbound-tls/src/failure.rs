//! Why a connection could not be made, in words for a person.
//!
//! What a library says of a failed connection is written for whoever wrote the
//! program, and `reqwest` leaves even that among an error's causes. Every
//! client this crate makes has its connection failures put into words here, by
//! [`ExplainFailures`], and `reqwest` then tells them in the error of the
//! request they failed: a caller that prints the error has said which way the
//! connection failed. [`ConnectFailure::beneath`] tells a caller that it was
//! the connection that failed at all.
//!
//! The words follow a sentence that names the server, and speak of it as "it".

use std::error::Error;
use std::fmt;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use reqwest::secure_connect::Explained;
use rustls::CertificateError;

use crate::connector::{TooOld, WrongCertificate};

type BoxError = Box<dyn Error + Send + Sync>;

/// A connection that could not be made. It is told in words for a person, and
/// what the library said of it is its source.
#[derive(Debug)]
pub struct ConnectFailure {
    words: String,
    source: BoxError,
}

impl ConnectFailure {
    /// The connection failure that `error` came of, where one did.
    pub fn beneath<'a>(error: &'a (dyn Error + 'static)) -> Option<&'a Self> {
        causes(error).find_map(|cause| cause.downcast_ref())
    }
}

impl fmt::Display for ConnectFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.words)
    }
}

impl Error for ConnectFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&*self.source)
    }
}

/// `error` and each cause beneath it. What an [`io::Error`] was made from is
/// one of them, which its own `source` passes over.
fn causes<'a>(error: &'a (dyn Error + 'static)) -> impl Iterator<Item = &'a (dyn Error + 'static)> {
    std::iter::successors(Some(error), |error| {
        let error: &'a (dyn Error + 'static) = *error;
        match error
            .downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref)
        {
            Some(inner) => Some(inner as &(dyn Error + 'static)),
            None => error.source(),
        }
    })
}

/// Why `error` kept a connection from being made, for a caller that dials a
/// server itself.
pub fn in_words(error: &(dyn Error + 'static)) -> String {
    for cause in causes(error) {
        if let Some(refused) = cause.downcast_ref::<TooOld>() {
            return refused.to_string();
        }
        if let Some(WrongCertificate(wrong)) = cause.downcast_ref() {
            return format!("its certificate is not one this machine trusts: {wrong}");
        }
        if let Some(error) = cause.downcast_ref::<rustls::Error>() {
            return match error {
                rustls::Error::InvalidCertificate(wrong) => certificate(wrong),
                other => format!("it and Swage could not agree on a secure connection: {other}"),
            };
        }
        if let Some(words) = cause.downcast_ref::<io::Error>().and_then(network) {
            return words;
        }
    }
    let last = causes(error).last().unwrap_or(error);
    last.to_string()
}

/// What the machine's network said, where there are plainer words for it.
fn network(error: &io::Error) -> Option<String> {
    // The standard library gives a name it could not look up no kind of its
    // own, and begins with these words.
    if error
        .to_string()
        .starts_with("failed to lookup address information")
    {
        return Some("no address could be found for its name".to_owned());
    }
    let why = match error.kind() {
        io::ErrorKind::ConnectionRefused => "nothing is listening there",
        io::ErrorKind::TimedOut => "it did not answer",
        io::ErrorKind::HostUnreachable | io::ErrorKind::NetworkUnreachable => {
            "this machine's network has no way to it"
        }
        io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::UnexpectedEof => "it closed the connection before it was made",
        _ => return None,
    };
    Some(format!("{why} ({error})"))
}

fn certificate(wrong: &CertificateError) -> String {
    match wrong {
        CertificateError::UnknownIssuer => {
            "its certificate is not one this machine trusts: the authority that signed it is not \
             among those the machine knows"
                .to_owned()
        }
        CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } => {
            format!("its certificate is for another name: {wrong}")
        }
        CertificateError::Expired | CertificateError::ExpiredContext { .. } => {
            format!("its certificate has expired: {wrong}")
        }
        CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => {
            format!("its certificate is not valid yet: {wrong}")
        }
        CertificateError::Other(wrong)
            if matches!(
                wrong.0.downcast_ref(),
                Some(webpki::Error::CaUsedAsEndEntity)
            ) =>
        {
            "its certificate is not one this machine trusts: it is the certificate of an \
             authority, as many self-signed ones are, and not one made for a server"
                .to_owned()
        }
        CertificateError::Other(wrong) => {
            format!("its certificate is not one this machine trusts: {wrong}")
        }
        other => format!("its certificate is not one this machine trusts: {other}"),
    }
}

/// Puts each connection a `reqwest` client fails to make into words.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ExplainFailures;

impl<S> tower_layer::Layer<S> for ExplainFailures {
    type Service = ExplainedConnector<S>;

    fn layer(&self, inner: S) -> Self::Service {
        ExplainedConnector(inner)
    }
}

/// A connector under [`ExplainFailures`].
#[derive(Clone, Debug)]
pub(crate) struct ExplainedConnector<S>(S);

impl<S, R> tower_service::Service<R> for ExplainedConnector<S>
where
    S: tower_service::Service<R, Error = BoxError>,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<S::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, destination: R) -> Self::Future {
        let connection = self.0.call(destination);
        Box::pin(async move {
            connection.await.map_err(|source| {
                let words = in_words(&*source);
                Explained::new(ConnectFailure { words, source }).into()
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::test_peer::{P384_CA, trusting};
    use crate::{PeerTrust, http_client_builder};

    async fn failure_of(address: &str) -> reqwest::Error {
        http_client_builder(&PeerTrust::for_address(address))
            .unwrap()
            .no_proxy()
            .build()
            .unwrap()
            .get(address)
            .send()
            .await
            .unwrap_err()
    }

    /// A port nothing listens on.
    async fn unused_port() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap().port()
    }

    #[tokio::test]
    async fn a_request_says_that_nothing_listens_where_it_went() {
        let port = unused_port().await;
        for scheme in ["http", "https"] {
            let error = failure_of(&format!("{scheme}://127.0.0.1:{port}/")).await;
            assert!(error.is_connect(), "{error:?}");
            assert!(ConnectFailure::beneath(&error).is_some(), "{error:?}");
            let told = error.without_url().to_string();
            assert!(
                told.starts_with("error sending request: nothing is listening there ("),
                "{told}"
            );
        }
    }

    #[tokio::test]
    async fn a_request_says_that_its_servers_name_has_no_address() {
        // A name reserved never to have one (RFC 6761, section 6.4).
        let error = failure_of("http://swage.invalid/").await;
        assert_eq!(
            error.without_url().to_string(),
            "error sending request: no address could be found for its name"
        );
    }

    #[tokio::test]
    async fn a_request_says_that_a_certificate_is_not_trusted() {
        use crate::test_peer::old::{self, OldPeer};
        use openssl::ssl::SslVersion;

        // One peer is verified by rustls and the other by OpenSSL.
        for newest in [SslVersion::TLS1_3, SslVersion::TLS1] {
            let peer = old::serve(OldPeer {
                newest,
                ..OldPeer::tls10()
            })
            .await;
            let error = http_client_builder(&trusting(&[P384_CA]))
                .unwrap()
                .build()
                .unwrap()
                .get(format!("https://localhost:{}/", peer.port))
                .send()
                .await
                .unwrap_err();
            let told = error.to_string();
            assert!(
                told.contains(": its certificate is not one this machine trusts: "),
                "{told}"
            );
        }
    }

    #[test]
    fn a_self_signed_certificate_is_told_without_the_librarys_name_for_it() {
        let wrong = std::sync::Arc::new(webpki::Error::CaUsedAsEndEntity);
        let error =
            rustls::Error::InvalidCertificate(CertificateError::Other(rustls::OtherError(wrong)));
        assert_eq!(
            in_words(&error),
            "its certificate is not one this machine trusts: it is the certificate of an \
             authority, as many self-signed ones are, and not one made for a server"
        );
    }

    #[tokio::test]
    async fn a_request_says_that_no_answer_came_in_time() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/", listener.local_addr().unwrap());
        let error = http_client_builder(&PeerTrust::no_certificate())
            .unwrap()
            .timeout(Duration::from_millis(50))
            .build()
            .unwrap()
            .get(address)
            .send()
            .await
            .unwrap_err();
        assert!(error.is_timeout(), "{error:?}");
        assert_eq!(
            error.without_url().to_string(),
            "error sending request: operation timed out"
        );
    }
}
