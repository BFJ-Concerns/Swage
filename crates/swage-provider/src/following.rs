//! One model's adapter, built again when what it was built from changes.
//!
//! An adapter is built with what it sends fixed inside it: its endpoint, its
//! key, what stands around its calls. Some of that can change while the
//! gateway runs, a provider's key first of all, and an adapter built before
//! the change must send nothing more. [`FollowingProvider`] holds one
//! adapter and asks, as each call begins, whether it is still the one to
//! send through; where it is not, the adapter is built again from its
//! [`AdapterSource`] and the call goes to the new one.
//!
//! # Where it sits
//!
//! Directly above the adapter and whatever records its attempts, and below
//! that adapter's retry:
//!
//! ```text
//! ModelRouterProvider
//!   RetryProvider              one for each model
//!     FollowingProvider        one for each model
//!       the source's adapter   built again on a change
//! ```
//!
//! Retry calls down again for every attempt, so an attempt made after a
//! backoff is made on the adapter built for what holds then. The router,
//! the retry layers and every other model's adapter stay as they are when
//! one adapter is built again, so nothing they hold is lost, and a caller
//! that keeps the router across the change keeps following it.
//!
//! # What moves a revision
//!
//! Whoever builds adapters keeps a [`Revision`] for each thing their
//! adapters are built from and calls [`Revision::advance`] once a change to
//! it is in place: one revision for each provider's key, so that one
//! provider's change builds no other provider's adapter. Every handle whose
//! adapter was built under that revision then builds again at its next
//! call, wherever the handle lives, with nothing keeping a list of them.
//! Building is lazy: a handle nobody calls builds nothing.
//!
//! What an adapter learns from its endpoint and should keep across a build
//! is held outside the adapter and handed to each build by the source, as
//! the limits an Anthropic endpoint states are
//! ([`crate::anthropic::StatedOutputLimits`]).
//!
//! # A request that is waiting to leave
//!
//! An attempt already handed to its adapter is built with the old adapter's
//! key. Where the install stands a [`CallWrapper`] around the provider's
//! calls, that request waits on the wrapper before it leaves, for as long
//! as the wrapper takes. The source therefore builds each adapter with its
//! wrapper passed through [`Lease::around`]: a request whose lease lapsed
//! while it waited is stopped unsent, as [`CallStopped`], with the source's
//! own reason. A stopped call is permanent, so it is not sent again with
//! the new key; whoever asked sends again. An install with no wrapper has
//! no such wait, and its request leaves as built.

use std::fmt;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use futures::{Stream, StreamExt};
use swage_core::{
    CompletionRequest, CompletionResponse, EffortCapability, ProviderAttemptDestination,
    ProviderError, StreamChunk, ToolCompletionRequest, ToolCompletionResponse,
};

use crate::call_wrapper::{Admitted, CallStopped, CallWrapper, OutgoingCall};
use crate::provider::{CallReport, LlmProvider};

/// How many times something adapters are built from has changed. Clones
/// share the count.
#[derive(Debug, Clone, Default)]
pub struct Revision(Arc<AtomicU64>);

impl Revision {
    /// Say that what adapters are built from has changed, and is in place
    /// to be read: every lease taken before this lapses.
    pub fn advance(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    /// Leave to send for an adapter built from here on. Take it before
    /// reading anything the adapter is built from, so that a change landing
    /// during the build lapses it.
    pub fn lease(&self) -> Lease {
        Lease {
            revision: self.clone(),
            taken_at: self.0.load(Ordering::SeqCst),
        }
    }
}

/// An adapter's leave to send: it holds until the [`Revision`] it was taken
/// from advances.
#[derive(Debug, Clone)]
pub struct Lease {
    revision: Revision,
    taken_at: u64,
}

impl Lease {
    /// Whether an adapter built under this lease is still the one to send
    /// through.
    pub fn holds(&self) -> bool {
        self.revision.0.load(Ordering::SeqCst) == self.taken_at
    }

    /// `wrapper` for an adapter built under this lease: a request that
    /// reaches it, or is let go by it, after the lease lapsed is stopped
    /// unsent with the reason `lapsed`, which its caller is shown. An
    /// install with no wrapper keeps none.
    pub fn around(
        &self,
        wrapper: Option<Arc<dyn CallWrapper>>,
        lapsed: impl Into<String>,
    ) -> Option<Arc<dyn CallWrapper>> {
        let wrapper = wrapper?;
        Some(Arc::new(WhileLeaseHolds {
            wrapper,
            lease: self.clone(),
            lapsed: lapsed.into(),
        }))
    }
}

/// A wrapper asked only about requests whose lease holds, and whose answer
/// lets a request go only while it still does.
struct WhileLeaseHolds {
    wrapper: Arc<dyn CallWrapper>,
    lease: Lease,
    lapsed: String,
}

impl fmt::Debug for WhileLeaseHolds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.wrapper.fmt(f)
    }
}

#[async_trait]
impl CallWrapper for WhileLeaseHolds {
    async fn before_send(&self, call: OutgoingCall) -> Result<Admitted, CallStopped> {
        let stopped = CallStopped {
            provider: call.provider.clone(),
            reason: self.lapsed.clone(),
        };
        if !self.lease.holds() {
            return Err(stopped);
        }
        let admitted = self.wrapper.before_send(call).await?;
        if !self.lease.holds() {
            return Err(stopped);
        }
        Ok(admitted)
    }
}

/// Builds one model's adapter from what it is configured with now.
#[async_trait]
pub trait AdapterSource: Send + Sync {
    /// The adapter for this source's model as things stand, with whatever
    /// records its attempts already around it. Every build serves the same
    /// model for the same configured provider. A source that cannot build
    /// an adapter that sends, its key unreadable for instance, returns one
    /// that answers every request with the reason.
    ///
    /// `lease` was taken before this was called; the adapter's wrapper is
    /// passed through [`Lease::around`].
    async fn build(&self, lease: &Lease) -> Arc<dyn LlmProvider>;
}

/// One model's adapter, built again by its source for the first call after
/// its lease lapses. See the [module documentation](self) for where it sits.
pub struct FollowingProvider {
    model_id: String,
    provider_id: Option<String>,
    following: Arc<Following>,
}

struct Following {
    revision: Revision,
    source: Arc<dyn AdapterSource>,
    held: RwLock<(Lease, Arc<dyn LlmProvider>)>,
    /// Held while one call builds the adapter, so that calls racing it share
    /// the one build.
    building: tokio::sync::Mutex<()>,
}

impl FollowingProvider {
    /// Follow `adapter`, which was built under `lease`, building it again
    /// through `source`. An operation that builds many adapters at once,
    /// reading each key once for all of them, takes each lease before its
    /// read and hands over what it built; a lone adapter is
    /// `source.build(&lease)` under a lease just taken.
    pub fn holding(
        lease: Lease,
        adapter: Arc<dyn LlmProvider>,
        source: Arc<dyn AdapterSource>,
    ) -> Self {
        Self {
            model_id: adapter.model_id().to_owned(),
            provider_id: adapter.configured_provider_id().map(str::to_owned),
            following: Arc::new(Following {
                revision: lease.revision.clone(),
                source,
                held: RwLock::new((lease, adapter)),
                building: tokio::sync::Mutex::new(()),
            }),
        }
    }
}

impl Following {
    /// The adapter held, and whether its lease still holds.
    fn held(&self) -> (bool, Arc<dyn LlmProvider>) {
        let held = self.held.read().unwrap_or_else(|error| error.into_inner());
        (held.0.holds(), Arc::clone(&held.1))
    }

    /// The adapter held, whether or not its lease holds: what the
    /// descriptions that cannot wait for a build answer from.
    fn last_built(&self) -> Arc<dyn LlmProvider> {
        self.held().1
    }

    /// The adapter for a call starting now: the one held, or one built
    /// again where its lease lapsed. A change that lands while the adapter
    /// is being built has it built again, so the call begins on an adapter
    /// whose lease held as it was handed over.
    async fn for_call(&self) -> Arc<dyn LlmProvider> {
        if let (true, adapter) = self.held() {
            return adapter;
        }
        let _building = self.building.lock().await;
        loop {
            if let (true, adapter) = self.held() {
                return adapter;
            }
            let lease = self.revision.lease();
            let adapter = self.source.build(&lease).await;
            *self.held.write().unwrap_or_else(|error| error.into_inner()) = (lease, adapter);
        }
    }
}

/// The descriptions that return at once answer for the adapter last built;
/// everything that sends builds first.
#[async_trait]
impl LlmProvider for FollowingProvider {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn effort_capability(&self, model: &str) -> Option<EffortCapability> {
        self.following.last_built().effort_capability(model)
    }

    fn output_limit(&self, model: &str) -> Option<u32> {
        self.following.last_built().output_limit(model)
    }

    fn configured_provider_id(&self) -> Option<&str> {
        self.provider_id.as_deref()
    }

    fn provider_request_snapshot(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> serde_json::Value {
        self.following
            .last_built()
            .provider_request_snapshot(request, stream)
    }

    fn provider_request_destination(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> Option<ProviderAttemptDestination> {
        self.following
            .last_built()
            .provider_request_destination(request, stream)
    }

    fn sends_requests(&self, request: &CompletionRequest) -> bool {
        self.following.last_built().sends_requests(request)
    }

    async fn count_tokens(
        &self,
        request: &CompletionRequest,
    ) -> Result<Option<u64>, ProviderError> {
        self.following.for_call().await.count_tokens(request).await
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.following.for_call().await.complete(request).await
    }

    async fn complete_with_tools(
        &self,
        request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        self.following
            .for_call()
            .await
            .complete_with_tools(request)
            .await
    }

    async fn complete_reporting(
        &self,
        request: CompletionRequest,
        report: &CallReport<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        self.following
            .for_call()
            .await
            .complete_reporting(request, report)
            .await
    }

    async fn complete_with_tools_reporting(
        &self,
        request: ToolCompletionRequest,
        report: &CallReport<'_>,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        self.following
            .for_call()
            .await
            .complete_with_tools_reporting(request, report)
            .await
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        let following = Arc::clone(&self.following);
        Box::pin(
            futures::stream::once(async move { following.for_call().await.stream(request) })
                .flatten(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use swage_core::FinishReason;

    use super::*;
    use crate::retry::{RetryConfig, RetryProvider};
    use crate::test_support::empty_completion_request;

    /// An adapter that sends `key`: it answers with it, or, given `change`,
    /// fails with a transient error as the key is changed under it.
    struct Sends {
        key: String,
        change: Option<Box<dyn Fn() + Send + Sync>>,
    }

    #[async_trait]
    impl LlmProvider for Sends {
        fn model_id(&self) -> &str {
            "model"
        }

        async fn complete(
            &self,
            _: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            if let Some(change) = &self.change {
                change();
                return Err(ProviderError::Network {
                    provider: "fixture".into(),
                    message: "unreachable".into(),
                });
            }
            Ok(CompletionResponse {
                content: self.key.clone(),
                input_tokens: 1,
                output_tokens: 1,
                usage_reported: true,
                finish_reason: FinishReason::Stop,
                provider_stop_reason: None,
                cost: None,
                model: None,
            })
        }

        async fn complete_with_tools(
            &self,
            _: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unreachable!("the fixture answers plain completions only")
        }

        fn stream(&self, _: CompletionRequest) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            unreachable!("the fixture answers plain completions only")
        }
    }

    /// A provider's key as a gateway would keep it: the value its adapters
    /// are built with, and the revision that advances when it changes.
    #[derive(Default)]
    struct Key {
        value: Mutex<String>,
        revision: Revision,
        builds: Mutex<Vec<String>>,
    }

    impl Key {
        fn holding(value: &str) -> Arc<Self> {
            let key = Arc::new(Self::default());
            *key.value.lock().unwrap() = value.into();
            key
        }

        /// The change is in place before the revision says so.
        fn change(&self, value: &str) {
            *self.value.lock().unwrap() = value.into();
            self.revision.advance();
        }

        fn builds(&self) -> Vec<String> {
            self.builds.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl AdapterSource for Key {
        async fn build(&self, _: &Lease) -> Arc<dyn LlmProvider> {
            let key = self.value.lock().unwrap().clone();
            self.builds.lock().unwrap().push(key.clone());
            Arc::new(Sends { key, change: None })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_retry_after_a_change_is_made_on_the_adapter_built_again() {
        let key = Key::holding("old");
        let lease = key.revision.lease();
        let failing = Arc::new(Sends {
            key: "old".into(),
            change: Some(Box::new({
                let key = Arc::clone(&key);
                move || key.change("new")
            })),
        });
        let chain = RetryProvider::new(
            FollowingProvider::holding(lease, failing, key.clone()),
            RetryConfig {
                max_retries: 1,
                initial_backoff: Duration::from_secs(1),
                max_backoff: Duration::from_secs(1),
            },
        );

        let response = chain
            .complete(empty_completion_request())
            .await
            .expect("the retry is answered");

        assert_eq!(response.content, "new");
        assert_eq!(key.builds(), ["new"]);
    }

    #[tokio::test]
    async fn an_adapter_whose_lease_holds_is_not_built_again() {
        let key = Key::holding("kept");
        let lease = key.revision.lease();
        let adapter = key.build(&lease).await;
        let handle = FollowingProvider::holding(lease, adapter, key.clone());

        for _ in 0..2 {
            let response = handle.complete(empty_completion_request()).await;
            assert_eq!(response.expect("answered").content, "kept");
        }

        assert_eq!(key.builds(), ["kept"]);
    }

    /// A wrapper that lets every request go, after the key is changed
    /// while the request waits on it.
    #[derive(Debug)]
    struct ChangedWhileWaiting(Revision);

    #[async_trait]
    impl CallWrapper for ChangedWhileWaiting {
        async fn before_send(&self, _: OutgoingCall) -> Result<Admitted, CallStopped> {
            self.0.advance();
            Ok(Admitted::default())
        }
    }

    #[tokio::test]
    async fn a_request_let_go_after_its_lease_lapsed_is_stopped_unsent() {
        let revision = Revision::default();
        let wrapper = revision
            .lease()
            .around(
                Some(Arc::new(ChangedWhileWaiting(revision.clone()))),
                "its key changed while the request waited",
            )
            .expect("a wrapped install stays wrapped");

        let stopped = wrapper
            .before_send(OutgoingCall {
                provider: "acme".into(),
                method: reqwest::Method::POST,
                url: "https://acme.example".parse().expect("url"),
                headers: Default::default(),
                body: Default::default(),
            })
            .await
            .err()
            .expect("the request is stopped");

        assert_eq!(
            stopped,
            CallStopped {
                provider: "acme".into(),
                reason: "its key changed while the request waited".into(),
            }
        );
        assert!(revision.lease().around(None, "unused").is_none());
    }
}
