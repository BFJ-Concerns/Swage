//! Which session and turn a completion is made for, what it is for, and
//! which recorded attempt a request to a provider's endpoint is sent for.
//!
//! A provider call carries no session of its own, so whoever runs a turn
//! sets [`COMPLETION_ATTRIBUTION`] around it, and a provider that records
//! its completions reads it when a call starts. A completion made outside
//! any such scope has no attribution.
//!
//! What a call is for is named the same way, by whoever asks for it
//! ([`made_for`]): a turn names its rounds around the whole of its
//! execution, and anything else the turn asks a model for on the way, a
//! summary or a judgement, names itself around its own call, the nearer
//! name standing. A call nobody named is recorded as for nothing known
//! ([`current_purpose`]). A call made outside any session can still be
//! work several sessions set going. It names those sessions beside its
//! purpose ([`MadeFor::causing_sessions`]).
//!
//! An attempt is named the same way, one layer down. Whoever opens the
//! record of an attempt names it ([`opening_attempt`], [`during_attempt`])
//! around the call that makes the attempt, and everything beneath reads the
//! name with [`current_attempt`]: a provider that records what the attempt
//! sent, and the transport, which hands the name to what stands around the
//! call (`OutgoingCall::attempt`). So a record made beneath an attempt says
//! which attempt it belongs to in the words the attempt's own record uses,
//! and the two are joined on that name with nothing inferred from order or
//! time. A request sent outside any such scope belongs to no named attempt.

use std::future::Future;

pub use swage_protocol::hosting::ModelCallPurpose;
use uuid::Uuid;

use crate::live_work::LiveWork;

/// The session a completion serves and, where one is known, its turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompletionAttribution {
    pub session_id: Uuid,
    pub turn_id: Option<Uuid>,
}

tokio::task_local! {
    /// Set around a turn's execution so that every completion the turn makes
    /// on its own task — its rounds and any summary it asks for on the way —
    /// names its session and turn.
    pub static COMPLETION_ATTRIBUTION: CompletionAttribution;
}

/// The attribution of the turn running on this task, if any.
pub fn current_attribution() -> Option<CompletionAttribution> {
    COMPLETION_ATTRIBUTION
        .try_with(|attribution| *attribution)
        .ok()
}

/// What a completion is for and which sessions asked for it when it
/// runs outside a session. A turn's own attribution takes precedence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MadeFor {
    pub purpose: ModelCallPurpose,
    causing_sessions: Vec<Uuid>,
}

impl MadeFor {
    /// A call made for `purpose` in whatever session it is attributed to.
    #[must_use]
    pub fn purpose(purpose: ModelCallPurpose) -> Self {
        Self {
            purpose,
            causing_sessions: Vec::new(),
        }
    }

    /// Name the sessions that caused this call, in order of preference
    /// for filing the completion. An optional single session works too.
    #[must_use]
    pub fn outside_a_session(
        purpose: ModelCallPurpose,
        sessions: impl IntoIterator<Item = Uuid>,
    ) -> Self {
        let mut call = Self::purpose(purpose);
        for session in sessions {
            if !call.causing_sessions.contains(&session) {
                call.causing_sessions.push(session);
            }
        }
        call
    }

    /// Each cause once, in the order supplied. The first owns the record.
    #[must_use]
    pub fn causing_sessions(&self) -> &[Uuid] {
        &self.causing_sessions
    }
}

tokio::task_local! {
    /// Set around the calls made for one purpose. Private, so that
    /// [`made_for`] is the only way in.
    static MADE_FOR: MadeFor;
}

/// What the call being made on this task is for, if whoever asked for it
/// said.
pub fn current_purpose() -> Option<MadeFor> {
    MADE_FOR.try_with(Clone::clone).ok()
}

/// Run `future` with every completion it makes named as made for
/// `made_for`, but for those a nearer scope names otherwise.
pub async fn made_for<F: Future>(made_for: MadeFor, future: F) -> F::Output {
    MADE_FOR.scope(made_for, future).await
}

/// The key a provider that routes requests to its prompt cache by one is
/// sent, so that every request of a conversation, its tool rounds and
/// whatever is forked from it, reach the machine holding its cache: the
/// session's id. `None` outside a session.
pub fn prompt_cache_key() -> Option<String> {
    current_attribution().map(|attribution| attribution.session_id.to_string())
}

/// Names one attempt at a provider call, in the words its record uses: a
/// retried stream names each attempt by the `id` of the
/// `ProviderAttemptRecord` it opens for it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AttemptId(pub String);

impl AttemptId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for AttemptId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

tokio::task_local! {
    /// Set around the call that makes one attempt, by whoever records the
    /// attempt. Private, so that the two scopes below are the only ways in.
    static PROVIDER_ATTEMPT: AttemptId;
}

/// The attempt the request being made on this task is sent for, if whoever
/// records the attempt named it.
pub fn current_attempt() -> Option<AttemptId> {
    PROVIDER_ATTEMPT.try_with(Clone::clone).ok()
}

/// Call `open` as the attempt `attempt` names. This is the scope for an
/// attempt that streams: `open` is the call that asks a provider for the
/// attempt's stream, and what the provider spawns to serve the stream
/// keeps the name (`CallPurpose`), though the stream is read after `open`
/// has returned.
pub fn opening_attempt<T>(attempt: AttemptId, open: impl FnOnce() -> T) -> T {
    PROVIDER_ATTEMPT.sync_scope(attempt, open)
}

/// Run `future` as the attempt `attempt` names. This is the scope for an
/// attempt that is one awaited call.
pub async fn during_attempt<F: Future>(attempt: AttemptId, future: F) -> F::Output {
    PROVIDER_ATTEMPT.scope(attempt, future).await
}

/// What a provider call is made for, as the task that asked for it holds
/// it: taken where the call is asked for and set again around what is
/// spawned to serve it, so the work a provider does on a task of its own
/// still names the turn and the attempt it serves. Anything added to what
/// a call is made for is carried here, so every spawn carries all of it.
#[derive(Clone)]
pub(crate) struct CallPurpose {
    work: Option<LiveWork>,
    attribution: Option<CompletionAttribution>,
    attempt: Option<AttemptId>,
    made_for: Option<MadeFor>,
}

impl CallPurpose {
    /// What the code running now is making its calls for.
    pub(crate) fn current() -> Self {
        Self {
            work: LiveWork::current(),
            attribution: current_attribution(),
            attempt: current_attempt(),
            made_for: current_purpose(),
        }
    }

    /// Run `future` as made for what this holds.
    pub(crate) async fn carried<F: Future>(self, future: F) -> F::Output {
        let Self {
            work,
            attribution,
            attempt,
            made_for: purpose,
        } = self;
        let future = async move {
            match work {
                Some(work) => work.within(future).await,
                None => future.await,
            }
        };
        let named = async move {
            match attempt {
                Some(attempt) => during_attempt(attempt, future).await,
                None => future.await,
            }
        };
        let purposed = async move {
            match purpose {
                Some(purpose) => made_for(purpose, named).await,
                None => named.await,
            }
        };
        match attribution {
            Some(attribution) => COMPLETION_ATTRIBUTION.scope(attribution, purposed).await,
            None => purposed.await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_call_names_the_nearest_purpose_around_it_and_none_outside_any() {
        assert_eq!(current_purpose(), None);
        let reply = MadeFor::purpose(ModelCallPurpose::Reply);
        let summary = MadeFor::purpose(ModelCallPurpose::ConversationSummary);
        made_for(reply.clone(), async {
            assert_eq!(current_purpose(), Some(reply.clone()));
            made_for(summary.clone(), async {
                assert_eq!(current_purpose(), Some(summary));
            })
            .await;
            assert_eq!(current_purpose(), Some(reply));
        })
        .await;
        assert_eq!(current_purpose(), None);
    }

    #[tokio::test]
    async fn what_is_spawned_to_serve_a_call_keeps_what_the_call_is_for() {
        let firing = Uuid::new_v4();
        let creator = Uuid::new_v4();
        let check =
            MadeFor::outside_a_session(ModelCallPurpose::ScheduleCheck, [firing, creator, firing]);
        let carried = made_for(check, async { CallPurpose::current() }).await;
        let seen = tokio::spawn(carried.carried(async { current_purpose() }))
            .await
            .expect("the spawned task ends");
        let seen = seen.expect("the spawned task knows what its call is for");
        assert_eq!(seen.purpose, ModelCallPurpose::ScheduleCheck);
        assert_eq!(seen.causing_sessions(), &[firing, creator]);
        assert_eq!(current_purpose(), None);
    }
}
