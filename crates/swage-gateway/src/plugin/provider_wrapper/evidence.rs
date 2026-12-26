//! What a provider publishes about itself, as a placed wrapper is handed
//! it.
//!
//! A wrapper's package holds no grant, so its handlers reach no network.
//! Its manifest declares instead the paths its wrapper is to be handed the
//! answers of (`swage_plugin::EvidenceDeclaration`), and before the
//! wrapper's `request` handler is entered for a call the gateway gathers
//! them ([`KeptEvidence::for_call`]), on the call's own task and outside
//! any handler, so that no other call waits on a read:
//!
//! - Where the declaration lets an answer be handed on, and the gateway
//!   holds one young enough that it read from the peer this call's
//!   connection reached, the handler is handed that copy with its age.
//! - Otherwise the gateway reads the path over the call's own connection
//!   (`HeldConnection::read`), the one the request leaves on, and records
//!   the read before its answer is handed on.
//!
//! An answer is kept under the peer it was read from: over TLS the public
//! key the peer proved it holds, and without TLS the address reached. A
//! connection to a peer with another key is therefore never handed what an
//! earlier peer published. A kept answer is what that peer published when
//! it was read, and a later read may answer otherwise; its age, and the
//! read its decision records name, say which it was.
//!
//! The read of an answer that may be kept is recorded under no
//! conversation, though it names the call it was made for: decisions in
//! other conversations name it, and it outlives the deletion of the one
//! it was read for.
//!
//! A path that cannot be read, or a read that cannot be recorded, stops
//! the call, as every other failure around a wrapped call does. An endpoint
//! that answers, with whatever status, has been read.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::json;
use sha2::{Digest as _, Sha384};
use swage_plugin::EvidenceClock;
use swage_protocol::plugin::provider_call::{PeerConnection, ProviderEvidence};
use swage_provider::{HeldConnection, Published};

use super::{CallRecord, ServingWrapper, audit_failure, call_bytes, described, text_headers};

/// The audit event kind of one read of what a provider's endpoint
/// publishes, made for a placed wrapper.
pub(crate) const EVIDENCE_READ_EVENT: &str = "provider_evidence_read";

/// The answers the gateway holds to hand on, each until its declaration's
/// age is up by `clock`.
#[derive(Default)]
pub(super) struct KeptEvidence {
    held: Mutex<HashMap<Source, Kept>>,
    clock: EvidenceClock,
}

/// One declared source as one wrapper reads it from one peer.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Source {
    plugin: String,
    revision: u32,
    wrapper: String,
    name: String,
    /// The endpoint's origin, as the call's record gives it.
    endpoint: String,
    /// The peer's public key digest over TLS, and its address without.
    peer: String,
}

struct Kept {
    answer: Answer,
    /// When the answer's age is up; `None` where that is past what the
    /// clock can count.
    until: Option<Instant>,
}

/// One answer to a read of a declared source.
#[derive(Clone)]
struct Answer {
    published: Published,
    /// When it arrived, which its age is taken from.
    read: Instant,
    /// The record of the read that fetched it, which every decision made on
    /// it names.
    origin: ReadRecord,
}

/// The read an answer came from, as a decision made on it records it.
#[derive(Clone, serde::Serialize)]
struct ReadRecord {
    /// The id of the read's `provider_evidence_read` event.
    read_event: String,
    read_at: chrono::DateTime<chrono::Utc>,
    /// The SHA-384 of the answer's body, in lower-case hexadecimal.
    sha384: String,
}

/// What a wrapper's `request` handler is handed of the evidence it declares,
/// with when each answer was read, so that its age is taken as the handler
/// is entered (`swage_plugin::HandedRequest`).
pub(super) struct Gathered {
    pub(super) evidence: BTreeMap<String, ProviderEvidence>,
    pub(super) read: BTreeMap<String, Instant>,
    /// The clock `read` was taken from.
    pub(super) clock: EvidenceClock,
    /// For each source, the read its answer came from and whether it was
    /// kept from an earlier call, as a record of the wrapper's decision
    /// holds it.
    pub(super) origins: serde_json::Map<String, serde_json::Value>,
}

impl KeptEvidence {
    /// Nothing kept yet, with ages told by `clock`.
    pub(super) fn told_by(clock: EvidenceClock) -> Self {
        Self {
            held: Mutex::default(),
            clock,
        }
    }

    /// What `wrapper`'s `request` handler is handed for the call `record`
    /// describes, whose request leaves on `connection`: an answer for
    /// every source the wrapper declares, or why the call is stopped.
    ///
    /// A kept answer that outlives its declaration while the call's other
    /// sources are read, or while another is read again, is read again, so
    /// none is handed on older than its declaration allows when the
    /// gathering ends. The exception is an answer that outlives it a second
    /// time, because the other reads take longer than its age allows: that
    /// one is handed on with its age, which says so.
    pub(super) async fn for_call(
        &self,
        wrapper: &ServingWrapper,
        connection: &HeldConnection,
        record: &CallRecord,
    ) -> Result<Gathered, String> {
        let mut answers = BTreeMap::new();
        for declared in &wrapper.evidence {
            let source = source(wrapper, declared, connection, record);
            let answer = match self.kept(&source) {
                Some(kept) => (kept, true),
                None => (
                    self.read(wrapper, declared, source, connection, record)
                        .await?,
                    false,
                ),
            };
            answers.insert(declared.name.clone(), answer);
        }
        // Each read again can outlive another answer, one checked before it
        // included, so every answer is checked again after each. A source is
        // read again once at most, which ends the gathering where the reads
        // take longer than an age allows.
        let mut read_again = BTreeSet::new();
        while let Some(declared) = wrapper.evidence.iter().find(|declared| {
            let keeps = Duration::from_secs(declared.max_age_seconds);
            !read_again.contains(&declared.name)
                && answers.get(&declared.name).is_some_and(|(answer, _)| {
                    !keeps.is_zero()
                        && self.clock.now().saturating_duration_since(answer.read) >= keeps
                })
        }) {
            let source = source(wrapper, declared, connection, record);
            let answer = self
                .read(wrapper, declared, source, connection, record)
                .await?;
            answers.insert(declared.name.clone(), (answer, false));
            read_again.insert(declared.name.clone());
        }
        let mut gathered = Gathered {
            evidence: BTreeMap::new(),
            read: BTreeMap::new(),
            clock: self.clock.clone(),
            origins: serde_json::Map::new(),
        };
        for declared in &wrapper.evidence {
            let Some((
                Answer {
                    published,
                    read,
                    origin,
                },
                kept,
            )) = answers.remove(&declared.name)
            else {
                continue;
            };
            gathered.read.insert(declared.name.clone(), read);
            let mut handed = json!(origin);
            handed["kept"] = json!(kept);
            gathered.origins.insert(declared.name.clone(), handed);
            gathered.evidence.insert(
                declared.name.clone(),
                ProviderEvidence {
                    path: declared.path.clone(),
                    status: published.status.as_u16(),
                    headers: text_headers(&published.headers),
                    body: call_bytes(&published.body),
                    // Taken as the handler is entered.
                    age_seconds: 0,
                },
            );
        }
        Ok(gathered)
    }

    /// Read `declared` from the call's endpoint over `connection`, record
    /// the read, and keep the answer for `source` where its declaration
    /// allows: the answer, when it arrived and the record of the read.
    async fn read(
        &self,
        wrapper: &ServingWrapper,
        declared: &swage_plugin::EvidenceDeclaration,
        source: Source,
        connection: &HeldConnection,
        record: &CallRecord,
    ) -> Result<Answer, String> {
        let peer = connection.peer();
        let published = connection.read(&declared.path).await.map_err(|error| {
            // The caller is told that the evidence is missing, never the
            // path a variant declared; the log keeps that and the
            // transport's own words.
            tracing::warn!(
                plugin = %wrapper.placed.plugin,
                wrapper = %wrapper.placed.wrapper,
                evidence = %declared.name,
                path = %declared.path,
                %error,
                "what a provider publishes could not be read for a wrapper"
            );
            format!(
                "{} could not be handed what provider {} publishes about itself",
                described(wrapper),
                record.scope.provider
            )
        })?;
        let arrived = self.clock.now();
        let read_at = chrono::Utc::now();
        let sha384 = Sha384::digest(&published.body)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let keeps = Duration::from_secs(declared.max_age_seconds);
        let event = read_event(record, &wrapper.placed, declared, peer, &published, &sha384);
        let answer = Answer {
            published,
            read: arrived,
            origin: ReadRecord {
                read_event: event.id.clone(),
                read_at,
                sha384,
            },
        };
        if !record.write(vec![event]).await {
            return Err(audit_failure());
        }
        if !keeps.is_zero() {
            self.keep(source, &answer, keeps);
        }
        Ok(answer)
    }

    /// The answer held for `source`, while its age is not up.
    fn kept(&self, source: &Source) -> Option<Answer> {
        let now = self.clock.now();
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(source)
            .filter(|kept| kept.until.is_none_or(|until| now < until))
            .map(|kept| kept.answer.clone())
    }

    /// Hold `answer` for `source` for `keeps`, letting go of every answer
    /// whose age is up. An answer read later for the same source, by a call
    /// whose record was written first, is kept in its place. A `keeps` too
    /// long for the clock to count holds the answer until the gateway
    /// stops.
    fn keep(&self, source: Source, answer: &Answer, keeps: Duration) {
        let read = answer.read;
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        held.retain(|_, kept| kept.until.is_none_or(|until| read < until));
        if held
            .get(&source)
            .is_some_and(|kept| kept.answer.read > read)
        {
            return;
        }
        held.insert(
            source,
            Kept {
                answer: answer.clone(),
                until: read.checked_add(keeps),
            },
        );
    }
}

/// `declared` as `wrapper` reads it from the peer `connection` reached for
/// the call `record` describes.
/// The record of a read of `declared` from `peer` for the wrapper `placed`,
/// which answered `published`, whose body's SHA-384 is `sha384`.
pub(super) fn read_event(
    record: &CallRecord,
    placed: &swage_config::PlacedWrapper,
    declared: &swage_plugin::EvidenceDeclaration,
    peer: &PeerConnection,
    published: &Published,
    sha384: &str,
) -> swage_storage::model::NewAuditEvent {
    let mut event = record.of(placed).event(
        EVIDENCE_READ_EVENT,
        format!(
            "What provider {} publishes at {} was read for a wrapper",
            record.scope.provider, declared.path
        ),
        json!({
            "evidence": declared.name,
            "path": declared.path,
            "peer_address": peer.address,
            "peer_public_key_sha384": peer
                .tls
                .as_ref()
                .map(|session| &session.public_key_sha384),
            "status": published.status.as_u16(),
            "bytes": published.body.len(),
            "sha384": sha384,
        }),
        &record.secret_values(),
    );
    // An answer that may be kept is handed to calls in any conversation,
    // and the read their decisions name outlives the deletion of the one
    // it was made for.
    if declared.max_age_seconds > 0 {
        event.session_id = None;
    }
    event
}

/// Who a kept answer was read from: the peer's public key over TLS, so
/// that another key answering at the same address is never handed it, and
/// its address without.
fn peer_identity(peer: &PeerConnection) -> String {
    peer.tls.as_ref().map_or_else(
        || peer.address.clone(),
        |session| session.public_key_sha384.clone(),
    )
}

fn source(
    wrapper: &ServingWrapper,
    declared: &swage_plugin::EvidenceDeclaration,
    connection: &HeldConnection,
    record: &CallRecord,
) -> Source {
    Source {
        plugin: wrapper.placed.plugin.clone(),
        revision: wrapper.placed.revision,
        wrapper: wrapper.placed.wrapper.clone(),
        name: declared.name.clone(),
        endpoint: record.scope.url.clone(),
        peer: peer_identity(connection.peer()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> Source {
        Source {
            plugin: "attested-calls".to_owned(),
            revision: 1,
            wrapper: "attested".to_owned(),
            name: "report".to_owned(),
            endpoint: "https://provider.example/v1/".to_owned(),
            peer: "peer-key".to_owned(),
        }
    }

    fn answer(body: &'static str, read: Instant) -> Answer {
        Answer {
            published: Published {
                status: reqwest::StatusCode::OK,
                headers: reqwest::header::HeaderMap::new(),
                body: bytes::Bytes::from_static(body.as_bytes()),
            },
            read,
            origin: ReadRecord {
                read_event: body.to_owned(),
                read_at: chrono::Utc::now(),
                sha384: String::new(),
            },
        }
    }

    fn tls_peer(address: &str, key: &str) -> PeerConnection {
        PeerConnection {
            address: address.to_owned(),
            tls: Some(swage_protocol::plugin::provider_call::TlsSession {
                version: swage_protocol::plugin::provider_call::TlsVersion::Tls13,
                group: Some("X25519MLKEM768".to_owned()),
                cipher_suite: "TLS_AES_256_GCM_SHA384".to_owned(),
                certificates: vec![format!("certificate-of-{key}")],
                public_key_sha384: key.to_owned(),
                exporter: None,
            }),
        }
    }

    /// A kept answer from a TLS peer is held for the key that answered it:
    /// another key answering at the same address is never handed it, and
    /// the same key at another address is.
    #[test]
    fn a_tls_peers_kept_answer_is_held_for_its_key_not_its_address() {
        let kept = KeptEvidence::default();
        let held_for = |peer: &PeerConnection| Source {
            peer: peer_identity(peer),
            ..source()
        };
        let keeps = Duration::from_secs(60);
        kept.keep(
            held_for(&tls_peer("203.0.113.7:443", "key-a")),
            &answer("attested by a", Instant::now()),
            keeps,
        );
        assert!(
            kept.kept(&held_for(&tls_peer("203.0.113.7:443", "key-b")))
                .is_none(),
            "another key at the same address"
        );
        let same_key = kept
            .kept(&held_for(&tls_peer("203.0.113.8:443", "key-a")))
            .expect("the same key keeps its own");
        assert_eq!(same_key.published.body, "attested by a");

        // Without TLS, a peer is known by its address alone.
        let plain = PeerConnection {
            address: "203.0.113.9:80".to_owned(),
            tls: None,
        };
        kept.keep(held_for(&plain), &answer("plain", Instant::now()), keeps);
        assert_eq!(
            kept.kept(&held_for(&plain)).expect("held").published.body,
            "plain"
        );
    }

    #[test]
    fn an_answer_kept_longer_than_the_clock_counts_is_held_not_a_panic() {
        let kept = KeptEvidence::default();
        kept.keep(
            source(),
            &answer("report", Instant::now()),
            Duration::from_secs(u64::MAX),
        );
        let answer = kept.kept(&source()).expect("held");
        assert_eq!(answer.published.body, "report");
    }

    #[test]
    fn an_answer_read_later_replaces_one_read_earlier() {
        let kept = KeptEvidence::default();
        let earlier = Instant::now();
        let later = earlier + Duration::from_millis(5);
        let keeps = Duration::from_secs(60);
        kept.keep(source(), &answer("older", earlier), keeps);
        kept.keep(source(), &answer("newer", later), keeps);
        let answer = kept.kept(&source()).expect("held");
        assert_eq!(
            (answer.published.body.as_ref(), answer.read),
            (b"newer".as_ref(), later)
        );
    }

    #[test]
    fn an_answer_read_earlier_does_not_replace_one_read_later() {
        let kept = KeptEvidence::default();
        let earlier = Instant::now();
        let later = earlier + Duration::from_millis(5);
        let keeps = Duration::from_secs(60);
        kept.keep(source(), &answer("newer", later), keeps);
        kept.keep(source(), &answer("older", earlier), keeps);
        let answer = kept.kept(&source()).expect("held");
        assert_eq!(
            (answer.published.body.as_ref(), answer.read),
            (b"newer".as_ref(), later)
        );
    }
}
