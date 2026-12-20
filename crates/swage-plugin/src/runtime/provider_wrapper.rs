//! A provider wrapper's two handlers, as a host standing the wrapper
//! around its provider calls invokes them. Like a provider adapter's
//! translations, the calls carry no session context: the session and turn a
//! call serves, where it serves one, ride in the request the handler is
//! handed. The exchange with the endpoint belongs to the caller's
//! cancellable provider future or stream, outside the isolate queue.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;
use swage_protocol::plugin::provider_call::{
    ProviderCallReply, ProviderCallRequest, ReplyDecision, RequestDecision,
};

use super::{InvocationKind, PluginError, PluginHost, PluginRuntime, ProgramId};

/// A request as a wrapper's `request` handler is handed it, with when each
/// answer in its `evidence` was read.
///
/// The runtime writes an invocation's input as its isolate takes it up, so
/// each answer's `age_seconds` is how long before the handler was entered
/// the answer was read: neither the gathering of the request's other
/// evidence nor the wait for the isolate leaves it younger than it is.
pub struct HandedRequest<'a> {
    pub request: &'a ProviderCallRequest,
    /// When each answer in the request's `evidence` was read, by its name.
    pub evidence_read: BTreeMap<String, Instant>,
    /// The clock `evidence_read` was taken from, which the ages are told by.
    pub clock: EvidenceClock,
}

impl<'a> HandedRequest<'a> {
    /// `request`, whose evidence, if it holds any, was read just now.
    pub fn now(request: &'a ProviderCallRequest) -> Self {
        let clock = EvidenceClock::default();
        let read = clock.now();
        Self {
            request,
            evidence_read: request
                .evidence
                .keys()
                .map(|name| (name.clone(), read))
                .collect(),
            clock,
        }
    }
}

impl Serialize for HandedRequest<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.evidence_read.is_empty() {
            return self.request.serialize(serializer);
        }
        let mut request = self.request.clone();
        let entered = self.clock.now();
        for (name, read) in &self.evidence_read {
            if let Some(evidence) = request.evidence.get_mut(name) {
                evidence.age_seconds = entered.saturating_duration_since(*read).as_secs();
            }
        }
        request.serialize(serializer)
    }
}

/// The clock an answer's age is told by: the system's monotonic clock, or
/// one that stands still until it is moved on ([`Self::moved_by_hand`]), so
/// that an age depends on nothing but what moved it.
#[derive(Clone, Default)]
pub struct EvidenceClock(Option<Arc<HandClock>>);

/// A clock that reads `start` plus however far it has been moved on.
struct HandClock {
    start: Instant,
    moved_millis: AtomicU64,
}

impl EvidenceClock {
    /// A clock standing still at the moment it is made.
    pub fn moved_by_hand() -> Self {
        Self(Some(Arc::new(HandClock {
            start: Instant::now(),
            moved_millis: AtomicU64::new(0),
        })))
    }

    /// Move a hand-moved clock on by `by`; the system's clock moves itself
    /// and is left as it is.
    pub fn move_on(&self, by: Duration) {
        if let Some(clock) = &self.0 {
            let millis = u64::try_from(by.as_millis()).unwrap_or(u64::MAX);
            clock.moved_millis.fetch_add(millis, Ordering::SeqCst);
        }
    }

    /// What the clock reads now.
    pub fn now(&self) -> Instant {
        match &self.0 {
            None => Instant::now(),
            Some(clock) => {
                clock.start + Duration::from_millis(clock.moved_millis.load(Ordering::SeqCst))
            }
        }
    }
}

impl std::fmt::Debug for EvidenceClock {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(if self.0.is_some() {
            "EvidenceClock(moved by hand)"
        } else {
            "EvidenceClock(system)"
        })
    }
}

impl PluginRuntime {
    /// Hand the wrapper `name` a request before it is sent, once for each
    /// attempt, and return what the wrapper decided with the program that
    /// decided it. An error is not a decision: the caller sends nothing on
    /// one.
    pub async fn wrapper_request(
        &self,
        name: &str,
        request: &ProviderCallRequest,
        host: Option<Arc<dyn PluginHost>>,
    ) -> Result<(RequestDecision, ProgramId), PluginError> {
        self.wrapper_request_entering(name, &HandedRequest::now(request), host, Arc::default())
            .await
    }

    /// Also expose which program entered the handler if the awaiting caller goes away.
    pub async fn wrapper_request_entering(
        &self,
        name: &str,
        request: &HandedRequest<'_>,
        host: Option<Arc<dyn PluginHost>>,
        entered: Arc<AtomicU64>,
    ) -> Result<(RequestDecision, ProgramId), PluginError> {
        let decision = self
            .invoke_entering(
                InvocationKind::WrapperRequest,
                name,
                request,
                None,
                host,
                Arc::clone(&entered),
                None,
            )
            .await?;
        Ok((decision, ProgramId(entered.load(Ordering::SeqCst))))
    }

    /// Identify the live program that entered a request handler.
    pub fn entered_wrapper_program(entered: &AtomicU64) -> Option<ProgramId> {
        let id = entered.load(Ordering::SeqCst);
        (id != 0).then_some(ProgramId(id))
    }

    /// Tell the reply handler that a call is over and discard its answer.
    pub async fn wrapper_unfinished(
        &self,
        name: &str,
        reply: &ProviderCallReply,
        program: ProgramId,
        host: Option<Arc<dyn PluginHost>>,
    ) -> Result<(), PluginError> {
        self.invoke_entering::<serde::de::IgnoredAny>(
            InvocationKind::WrapperReply,
            name,
            reply,
            None,
            host,
            Arc::default(),
            Some(program),
        )
        .await
        .map(|_| ())
    }

    /// Hand the wrapper `name` one part of a reply before the caller reads
    /// it, in the program that decided the call's request, and return what
    /// the wrapper decided for that part. Where the isolate has since ended
    /// that program the part reaches no handler and the answer is
    /// [`PluginError::ProgramEnded`]. An error is not a decision: the
    /// caller reads no more of the reply on one.
    pub async fn wrapper_reply(
        &self,
        name: &str,
        reply: &ProviderCallReply,
        program: ProgramId,
        host: Option<Arc<dyn PluginHost>>,
    ) -> Result<ReplyDecision, PluginError> {
        self.invoke_entering(
            InvocationKind::WrapperReply,
            name,
            reply,
            None,
            host,
            Arc::default(),
            Some(program),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use swage_protocol::plugin::provider_call::{
        CallBytes, PeerConnection, ProviderCallRequest, ProviderEvidence,
    };

    use super::{EvidenceClock, HandedRequest};

    #[test]
    fn a_handed_requests_evidence_is_aged_as_it_is_written() {
        let evidence = |name: &str| {
            (
                name.to_owned(),
                ProviderEvidence {
                    path: format!("/{name}"),
                    status: 200,
                    headers: BTreeMap::new(),
                    body: CallBytes::Text(String::new()),
                    age_seconds: 0,
                },
            )
        };
        let request = ProviderCallRequest {
            purpose: swage_protocol::plugin::provider_call::ProviderCallPurpose::Round,
            call_id: uuid::Uuid::nil(),
            provider: "hosted".into(),
            method: "POST".into(),
            url: "https://api.example.com/".into(),
            headers: BTreeMap::new(),
            body: CallBytes::Text("{}".into()),
            session_id: None,
            turn_id: None,
            connection: PeerConnection {
                address: "203.0.113.7:443".into(),
                tls: None,
            },
            evidence: [evidence("old"), evidence("new")].into_iter().collect(),
        };
        let clock = EvidenceClock::moved_by_hand();
        let earlier = clock.now();
        clock.move_on(Duration::from_secs(3));
        let handed = HandedRequest {
            request: &request,
            evidence_read: [("old".to_owned(), earlier), ("new".to_owned(), clock.now())]
                .into_iter()
                .collect(),
            clock,
        };
        let written = serde_json::to_value(&handed).unwrap();
        assert_eq!(written["evidence"]["old"]["age_seconds"], 3);
        assert_eq!(written["evidence"]["new"]["age_seconds"], 0);
    }
}
