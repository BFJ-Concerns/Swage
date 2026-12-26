//! Servers too old for rustls, each asked over HTTP.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};

use openssl::ssl::SslVersion;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::*;
use crate::test_peer::old::{self, OldHash, OldKey, OldPeer, OldSession};
use crate::{TooOld, WebSocketError, allow_old_servers, open_websocket};

/// The list of allowed servers is the process's, so the tests that change it
/// take turns.
static ALLOWING: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(Default::default);

fn told(error: &reqwest::Error) -> String {
    std::iter::successors(Some(error as &dyn std::error::Error), |error| {
        error.source()
    })
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join(": ")
}

/// Connect to `peer` with nothing allowed, and say what the session was.
async fn connects(peer: OldPeer) -> (&'static str, String) {
    let peer = old::serve(peer).await;
    match fetch(peer.port, &[&peer.root]).await {
        Ok(answer) => assert_eq!(answer, "ok"),
        Err(error) => panic!("{}", told(&error)),
    }
    let session = peer.sessions().pop().unwrap();
    assert_eq!(session.requests, 1);
    (session.version, session.suite)
}

/// What a client says of `peer` when nothing is allowed. No request reaches
/// the peer.
async fn refusal(peer: OldPeer) -> TooOld {
    let offered = format!("{peer:?}");
    let peer = old::serve(peer).await;
    let error = fetch(peer.port, &[&peer.root]).await.expect_err(&offered);
    assert!(
        peer.sessions().iter().all(|session| session.requests == 0),
        "{:?}",
        peer.sessions()
    );
    let refused = TooOld::beneath(&error).unwrap_or_else(|| panic!("{}", told(&error)));
    assert_eq!(refused.server, format!("localhost:{}", peer.port));
    refused.clone()
}

#[tokio::test]
async fn a_server_a_current_system_connects_to_connects_with_nothing_set() {
    for suites in [
        // The RSA key exchange, with and without an AEAD cipher.
        "AES256-GCM-SHA384",
        "AES128-SHA",
        // Finite-field key exchange.
        "DHE-RSA-AES256-GCM-SHA384",
        "DHE-RSA-AES128-SHA",
        // Nothing but CBC ciphers.
        "ECDHE-RSA-AES256-SHA384",
        "ECDHE-RSA-AES128-SHA",
        "DES-CBC3-SHA",
    ] {
        let peer = OldPeer {
            suites,
            ..OldPeer::default()
        };
        assert_eq!(connects(peer).await, ("TLSv1.2", suites.to_owned()));
    }
}

#[tokio::test]
async fn a_server_with_an_elliptic_curve_key_and_only_cbc_ciphers_connects() {
    let suites = "ECDHE-ECDSA-AES256-SHA";
    let peer = OldPeer {
        suites,
        key: OldKey::P256,
        ..OldPeer::default()
    };
    assert_eq!(connects(peer).await, ("TLSv1.2", suites.to_owned()));
}

#[tokio::test]
async fn a_server_connects_whose_certificate_only_a_current_system_takes() {
    for (key, certificate_hash) in [
        (OldKey::Rsa(2048), OldHash::Sha1),
        (OldKey::Rsa(1024), OldHash::Sha256),
        (OldKey::Rsa(1024), OldHash::Sha1),
    ] {
        let peer = OldPeer {
            key,
            certificate_hash,
            ..OldPeer::default()
        };
        assert_eq!(connects(peer).await.0, "TLSv1.2");
    }
}

#[tokio::test]
async fn a_server_with_only_a_named_finite_field_connects() {
    let peer = OldPeer {
        suites: "DHE-RSA-AES256-GCM-SHA384",
        groups: "ffdhe2048",
        newest: SslVersion::TLS1_3,
        ..OldPeer::default()
    };
    assert_eq!(connects(peer).await.0, "TLSv1.3");
}

#[tokio::test]
async fn a_server_with_only_x448_connects() {
    let peer = OldPeer {
        suites: "ECDHE-RSA-AES256-GCM-SHA384",
        groups: "X448",
        newest: SslVersion::TLS1_3,
        ..OldPeer::default()
    };
    assert_eq!(connects(peer).await.0, "TLSv1.3");
}

#[tokio::test]
async fn an_old_server_gives_the_strongest_it_has() {
    // The server has no suite rustls speaks.
    let peer = OldPeer {
        suites: "AES128-SHA:AES256-GCM-SHA384:DHE-RSA-AES256-GCM-SHA384",
        chooses: false,
        ..OldPeer::default()
    };
    assert_eq!(connects(peer).await.1, "DHE-RSA-AES256-GCM-SHA384");
}

#[tokio::test]
async fn a_server_that_prefers_an_old_suite_gives_the_strong_one_it_also_has() {
    let peer = OldPeer {
        suites: "AES128-SHA:ECDHE-RSA-AES256-GCM-SHA384",
        ..OldPeer::default()
    };
    assert_eq!(connects(peer).await.1, "ECDHE-RSA-AES256-GCM-SHA384");
}

#[tokio::test]
async fn a_server_no_current_system_connects_to_is_refused_for_what_it_offers() {
    let tls11 = OldPeer {
        newest: SslVersion::TLS1_1,
        ..OldPeer::tls10()
    };
    assert_eq!(refusal(OldPeer::tls10()).await.offers, ["TLS 1.0"]);
    assert_eq!(refusal(tls11).await.offers, ["TLS 1.1"]);
    let short_key = OldPeer {
        key: OldKey::Rsa(768),
        ..OldPeer::default()
    };
    assert_eq!(refusal(short_key).await.offers, ["a 768-bit RSA key"]);
    let md5 = OldPeer {
        certificate_hash: OldHash::Md5,
        ..OldPeer::default()
    };
    assert_eq!(refusal(md5).await.offers, ["an MD5 signature"]);
    let brainpool = OldPeer {
        suites: "ECDHE-RSA-AES256-GCM-SHA384",
        groups: "brainpoolP384r1",
        ..OldPeer::default()
    };
    assert_eq!(
        refusal(brainpool).await.offers,
        ["the brainpoolP384r1 elliptic curve"]
    );
    let rc4 = OldPeer {
        suites: "RC4-SHA",
        ..OldPeer::default()
    };
    assert_eq!(
        refusal(rc4).await.offers,
        ["the TLS_RSA_WITH_RC4_128_SHA cipher suite"]
    );
    let dsa = OldPeer {
        key: OldKey::Dsa,
        suites: "DHE-DSS-AES128-SHA",
        groups: "ffdhe2048",
        ..OldPeer::default()
    };
    assert_eq!(
        refusal(dsa).await.offers,
        [
            "the TLS_DHE_DSS_WITH_AES_128_CBC_SHA cipher suite",
            "a 1024-bit DSA key"
        ]
    );
}

#[tokio::test]
async fn a_server_a_person_allows_connects_until_they_take_it_back() {
    let _turn = ALLOWING.lock().await;
    let allowed = old::serve(OldPeer::tls10()).await;
    let other = old::serve(OldPeer::tls10()).await;
    let client = http_client_builder(&trusting(&[&allowed.root, &other.root]))
        .unwrap()
        .build()
        .unwrap();
    let ask = |port: u16| client.get(format!("https://localhost:{port}/")).send();
    let answered = async |port: u16| ask(port).await.unwrap().text().await.unwrap();

    assert!(TooOld::beneath(&ask(allowed.port).await.unwrap_err()).is_some());

    allow_old_servers("the list", [("LOCALHOST", allowed.port)]);
    assert_eq!(answered(allowed.port).await, "ok");
    assert_eq!(answered(allowed.port).await, "ok");
    let session = allowed.sessions().pop().unwrap();
    assert_eq!((session.version, session.requests), ("TLSv1", 2));
    // The leave is for that server alone, though the other is on the same
    // host.
    let refused = ask(other.port).await.unwrap_err().to_string();
    let advice = format!("add localhost:{} to the list", other.port);
    assert!(refused.ends_with(&advice), "{refused}");

    // Allowing another leaves the connection open.
    allow_old_servers(
        "the list",
        [("localhost", allowed.port), ("localhost", other.port)],
    );
    assert_eq!(answered(allowed.port).await, "ok");
    assert_eq!(allowed.sessions().pop().unwrap().requests, 3);

    // Taking it back closes the connection the client was keeping.
    allow_old_servers("the list", [("localhost", other.port)]);
    assert!(TooOld::beneath(&ask(allowed.port).await.unwrap_err()).is_some());
    let requests: usize = allowed.sessions().iter().map(|s| s.requests).sum();
    assert_eq!(requests, 3);
    assert_eq!(answered(other.port).await, "ok");
    allow_old_servers::<&str>("the list", []);
}

#[tokio::test]
async fn a_server_a_person_allows_is_still_verified() {
    let _turn = ALLOWING.lock().await;
    let elsewhere = OldPeer {
        host: "elsewhere.example",
        ..OldPeer::tls10()
    };
    let misnamed = old::serve(elsewhere).await;
    let unknown = old::serve(OldPeer::tls10()).await;
    allow_old_servers(
        "the list",
        [("localhost", misnamed.port), ("localhost", unknown.port)],
    );
    let error = fetch(misnamed.port, &[&misnamed.root]).await.unwrap_err();
    assert!(
        told(&error).contains("hostname mismatch"),
        "{}",
        told(&error)
    );
    let error = fetch(unknown.port, &[&misnamed.root]).await.unwrap_err();
    assert!(
        told(&error).contains("invalid peer certificate"),
        "{}",
        told(&error)
    );
    for peer in [misnamed, unknown] {
        assert!(peer.sessions().iter().all(|session| session.requests == 0));
    }
    allow_old_servers::<&str>("the list", []);
}

#[tokio::test]
async fn an_old_server_is_verified_as_any_other_is() {
    let peer = old::serve(OldPeer {
        suites: "AES128-SHA",
        host: "elsewhere.example",
        ..OldPeer::default()
    })
    .await;
    let error = fetch(peer.port, &[&peer.root]).await.unwrap_err();
    assert!(
        told(&error).contains("hostname mismatch"),
        "{}",
        told(&error)
    );
    let error = fetch(peer.port, &[P384_CA]).await.unwrap_err();
    assert!(
        told(&error).contains("invalid peer certificate"),
        "{}",
        told(&error)
    );
}

/// Somebody between a client and the server on `port`, who breaks off the
/// first `broken` connections as an old server would and lets the rest
/// through. Returns their port and how many connections they have seen.
async fn between(port: u16, broken: usize) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let here = listener.local_addr().unwrap().port();
    let seen = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            if count.fetch_add(1, Ordering::SeqCst) < broken {
                let mut hello = [0_u8; 4096];
                let _ = client.read(&mut hello).await;
                // A fatal handshake_failure alert.
                let _ = client.write_all(&[21, 3, 3, 0, 2, 2, 40]).await;
                continue;
            }
            tokio::spawn(async move {
                let mut server = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            });
        }
    });
    (here, seen)
}

#[tokio::test]
async fn nobody_between_talks_a_strong_server_down() {
    for broken in [1, 2] {
        // A server that speaks everything from TLS 1.0 to TLS 1.3.
        let peer = old::serve(OldPeer {
            oldest: SslVersion::TLS1,
            newest: SslVersion::TLS1_3,
            suites: "ALL:@SECLEVEL=0",
            ..OldPeer::default()
        })
        .await;
        let (port, seen) = between(peer.port, broken).await;
        let error = fetch(port, &[&peer.root]).await.unwrap_err();
        assert!(
            told(&error).contains("HandshakeFailure"),
            "{}",
            told(&error)
        );
        assert!(TooOld::beneath(&error).is_none());
        assert_eq!(seen.load(Ordering::SeqCst), broken + 1);
        let sessions = peer.first_sessions(1).await;
        assert_eq!(
            sessions,
            [OldSession {
                version: "TLSv1.3",
                suite: "TLS_AES_256_GCM_SHA384".to_owned(),
                requests: 0,
            }]
        );
    }
}

/// An HTTP proxy that opens the tunnels it is asked for and counts them.
async fn proxy() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let here = listener.local_addr().unwrap().port();
    let tunnels = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&tunnels);
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let mut asked = Vec::new();
            while !asked.ends_with(b"\r\n\r\n") {
                asked.push(client.read_u8().await.unwrap());
            }
            let asked = String::from_utf8(asked).unwrap();
            let server = asked
                .strip_prefix("CONNECT localhost:")
                .and_then(|rest| rest.split(' ').next())
                .unwrap_or_else(|| panic!("no tunnel was asked for: {asked}"));
            let port: u16 = server.parse().unwrap();
            count.fetch_add(1, Ordering::SeqCst);
            let mut server = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            client.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
            tokio::spawn(async move {
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            });
        }
    });
    (here, tunnels)
}

#[tokio::test]
async fn an_old_server_connects_through_a_proxy() {
    let peer = old::serve(OldPeer {
        suites: "AES128-SHA",
        ..OldPeer::default()
    })
    .await;
    let (port, tunnels) = proxy().await;
    let answer = http_client_builder(&trusting(&[&peer.root]))
        .unwrap()
        .proxy(reqwest::Proxy::https(format!("http://127.0.0.1:{port}")).unwrap())
        .build()
        .unwrap()
        .get(format!("https://localhost:{}/", peer.port))
        .send()
        .await
        .unwrap();
    assert_eq!(answer.text().await.unwrap(), "ok");
    // One for the handshake that failed and one for the older one.
    assert_eq!(tunnels.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn an_answer_names_the_address_an_old_server_was_reached_at() {
    let peer = old::serve(OldPeer {
        suites: "AES128-SHA",
        ..OldPeer::default()
    })
    .await;
    let answer = http_client_builder(&trusting(&[&peer.root]))
        .unwrap()
        .build()
        .unwrap()
        .get(format!("https://localhost:{}/", peer.port))
        .send()
        .await
        .unwrap();
    assert_eq!(
        answer.remote_addr(),
        Some(([127, 0, 0, 1], peer.port).into())
    );
}

#[tokio::test]
async fn a_websocket_is_asked_for_on_an_old_servers_session() {
    let peer = old::serve(OldPeer {
        suites: "AES128-SHA",
        ..OldPeer::default()
    })
    .await;
    let trust = trusting(&[&peer.root]);
    // The peer speaks no WebSocket and answers the request plainly.
    let refused = open_websocket(format!("wss://localhost:{}/", peer.port), &trust)
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("200 OK"), "{refused}");
    assert_eq!(peer.sessions().pop().unwrap().requests, 1);

    let peer = old::serve(OldPeer::tls10()).await;
    let refused = open_websocket(
        format!("wss://localhost:{}/", peer.port),
        &trusting(&[&peer.root]),
    )
    .await
    .unwrap_err();
    assert!(matches!(refused, WebSocketError::TooOld(_)), "{refused}");
}
