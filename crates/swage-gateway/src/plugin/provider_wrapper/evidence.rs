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
//! earlier peer published, and a wrapper that compares its evidence with
//! the connection it is told of is handed nothing a fresh read would not
//! have given it, age apart.
//!
//! A path that cannot be read, or a read that cannot be recorded, stops
//! the call, as every other failure around a wrapped call does. An endpoint
//! that answers, with whatever status, has been read.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::json;
use sha2::{Digest as _, Sha384};
use swage_protocol::plugin::provider_call::ProviderEvidence;
use swage_provider::{HeldConnection, Published};

use super::{CallRecord, ServingWrapper, audit_failure, call_bytes, described, text_headers};

/// The audit event kind of one read of what a provider's endpoint
/// publishes, made for a placed wrapper.
pub(crate) const EVIDENCE_READ_EVENT: &str = "provider_evidence_read";

/// The answers the gateway holds to hand on, each until its declaration's
/// age is up.
#[derive(Default)]
pub(super) struct KeptEvidence(Mutex<HashMap<Source, Kept>>);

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
    read: Instant,
    /// When the answer's age is up; `None` where that is past what the
    /// clock can count.
    until: Option<Instant>,
    published: Published,
}

/// What a wrapper's `request` handler is handed of the evidence it declares,
/// with when each answer was read, so that its age is taken as the handler
/// is entered (`swage_plugin::HandedRequest`).
pub(super) struct Gathered {
    pub(super) evidence: BTreeMap<String, ProviderEvidence>,
    pub(super) read: BTreeMap<String, Instant>,
}

impl KeptEvidence {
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
                Some(kept) => kept,
                None => {
                    self.read(wrapper, declared, source, connection, record)
                        .await?
                }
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
                && answers
                    .get(&declared.name)
                    .is_some_and(|(_, read)| !keeps.is_zero() && read.elapsed() >= keeps)
        }) {
            let source = source(wrapper, declared, connection, record);
            let answer = self
                .read(wrapper, declared, source, connection, record)
                .await?;
            answers.insert(declared.name.clone(), answer);
            read_again.insert(declared.name.clone());
        }
        let mut gathered = Gathered {
            evidence: BTreeMap::new(),
            read: BTreeMap::new(),
        };
        for declared in &wrapper.evidence {
            let Some((published, read)) = answers.remove(&declared.name) else {
                continue;
            };
            gathered.read.insert(declared.name.clone(), read);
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
    /// allows: the answer and when it arrived.
    async fn read(
        &self,
        wrapper: &ServingWrapper,
        declared: &swage_plugin::EvidenceDeclaration,
        source: Source,
        connection: &HeldConnection,
        record: &CallRecord,
    ) -> Result<(Published, Instant), String> {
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
        let arrived = Instant::now();
        let event = record.of(&wrapper.placed).event(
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
                "sha384": Sha384::digest(&published.body)
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>(),
            }),
            &record.secret_values(),
        );
        if !record.write(vec![event]).await {
            return Err(audit_failure());
        }
        let keeps = Duration::from_secs(declared.max_age_seconds);
        if !keeps.is_zero() {
            self.keep(source, &published, arrived, keeps);
        }
        Ok((published, arrived))
    }

    /// The answer held for `source` and when it was read, while its age
    /// is not up.
    fn kept(&self, source: &Source) -> Option<(Published, Instant)> {
        let now = Instant::now();
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(source)
            .filter(|kept| kept.until.is_none_or(|until| now < until))
            .map(|kept| (kept.published.clone(), kept.read))
    }

    /// Hold `published`, read at `read`, for `source` for `keeps`, letting
    /// go of every answer whose age is up. An answer read later for the
    /// same source, by a call whose record was written first, is kept in
    /// its place. A `keeps` too long for the clock to count holds the
    /// answer until the gateway stops.
    fn keep(&self, source: Source, published: &Published, read: Instant, keeps: Duration) {
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        held.retain(|_, kept| kept.until.is_none_or(|until| read < until));
        if held.get(&source).is_some_and(|kept| kept.read > read) {
            return;
        }
        held.insert(
            source,
            Kept {
                read,
                until: read.checked_add(keeps),
                published: published.clone(),
            },
        );
    }
}

/// `declared` as `wrapper` reads it from the peer `connection` reached for
/// the call `record` describes.
fn source(
    wrapper: &ServingWrapper,
    declared: &swage_plugin::EvidenceDeclaration,
    connection: &HeldConnection,
    record: &CallRecord,
) -> Source {
    let peer = connection.peer();
    Source {
        plugin: wrapper.placed.plugin.clone(),
        revision: wrapper.placed.revision,
        wrapper: wrapper.placed.wrapper.clone(),
        name: declared.name.clone(),
        endpoint: record.scope.url.clone(),
        peer: peer.tls.as_ref().map_or_else(
            || peer.address.clone(),
            |session| session.public_key_sha384.clone(),
        ),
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

    fn published(body: &'static str) -> Published {
        Published {
            status: reqwest::StatusCode::OK,
            headers: reqwest::header::HeaderMap::new(),
            body: bytes::Bytes::from_static(body.as_bytes()),
        }
    }

    #[test]
    fn an_answer_kept_longer_than_the_clock_counts_is_held_not_a_panic() {
        let kept = KeptEvidence::default();
        kept.keep(
            source(),
            &published("report"),
            Instant::now(),
            Duration::from_secs(u64::MAX),
        );
        let (answer, _) = kept.kept(&source()).expect("held");
        assert_eq!(answer.body, "report");
    }

    #[test]
    fn an_answer_read_earlier_does_not_replace_one_read_later() {
        let kept = KeptEvidence::default();
        let earlier = Instant::now();
        let later = earlier + Duration::from_millis(5);
        let keeps = Duration::from_secs(60);
        kept.keep(source(), &published("newer"), later, keeps);
        kept.keep(source(), &published("older"), earlier, keeps);
        let (answer, read) = kept.kept(&source()).expect("held");
        assert_eq!((answer.body.as_ref(), read), (b"newer".as_ref(), later));
    }
}
