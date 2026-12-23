//! Which session and turn a completion is made for, and which recorded
//! attempt a request to a provider's endpoint is sent for.
//!
//! A provider call carries no session of its own, so whoever runs a turn
//! sets [`COMPLETION_ATTRIBUTION`] around it, and a provider that records
//! its completions reads it when a call starts. A completion made outside
//! any such scope has no attribution.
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

use uuid::Uuid;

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
#[derive(Debug, Clone)]
pub(crate) struct CallPurpose {
    attribution: Option<CompletionAttribution>,
    attempt: Option<AttemptId>,
}

impl CallPurpose {
    /// What the code running now is making its calls for.
    pub(crate) fn current() -> Self {
        Self {
            attribution: current_attribution(),
            attempt: current_attempt(),
        }
    }

    /// Run `future` as made for what this holds.
    pub(crate) async fn carried<F: Future>(self, future: F) -> F::Output {
        let Self {
            attribution,
            attempt,
        } = self;
        let named = async move {
            match attempt {
                Some(attempt) => during_attempt(attempt, future).await,
                None => future.await,
            }
        };
        match attribution {
            Some(attribution) => COMPLETION_ATTRIBUTION.scope(attribution, named).await,
            None => named.await,
        }
    }
}
