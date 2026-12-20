//! One attempt a wrapper admitted, from the request leaving to the
//! attempt's end, as the transport tells it to the wrapper.
//!
//! A wrapper that admits a request may hand back an [`AttemptWatch`] with
//! it ([`Admitted::watch`](super::Admitted)). The transport then owes the
//! watch two things, whether or not the wrapper reads the reply:
//!
//! 1. [`AttemptWatch::leaving`], once, with the request as it is about to
//!    leave: after everything the wrapper answered has been checked and
//!    applied, and before any of it is handed to the network. Nothing is
//!    sent until it returns, and nothing is sent where it returns a stop.
//!    This is where a record that must exist before the request leaves is
//!    committed.
//! 2. [`AttemptWatch::over`], exactly once, with how far the attempt got
//!    and what ended it ([`AttemptEnd`]): the reply read to its end, a
//!    rewrite the transport refused, a stop, a failure of the exchange, or
//!    whoever made the call letting go of it. Every path out of the
//!    transport tells it, a dropped future or reply included.
//!
//! The watch exists from the moment the wrapper hands it back. A wrapper
//! whose `before_send` stops the call, or is dropped before it answers,
//! has handed back no watch, and what it began there is its own to end.
//!
//! A watch is not a [`ReplyReader`](super::ReplyReader) and does not make
//! the reply a wrapped one: where no reader stands in front of the reply,
//! its bytes reach the adapter untouched and the adapter reads only as far
//! as it would with no wrapper. The watch is still told when that reading
//! is over.
//!
//! The attempt is named by whoever records it
//! ([`crate::attribution::AttemptId`]), and the name reaches the wrapper
//! with the request ([`OutgoingCall::attempt`](super::OutgoingCall)), so
//! what a watch records of the request that left can be joined to the
//! attempt's own record.

use async_trait::async_trait;
use bytes::Bytes;
use reqwest::header::{HeaderMap, HeaderName};

use super::CallStopped;

/// Follows one attempt the wrapper admitted, from the request leaving to
/// the attempt's end.
#[async_trait]
pub trait AttemptWatch: Send {
    /// The request as it is about to leave. Called once, after the
    /// transport has checked and applied what the wrapper answered, and
    /// before anything is sent. A stop returned here sends nothing: the
    /// call ends as one stopped before it was sent, and
    /// [`over`](Self::over) follows with [`EndCause::Stopped`].
    async fn leaving(&mut self, request: &LeavingRequest) -> Result<(), CallStopped>;

    /// The attempt is over. Called exactly once for every watch handed
    /// back with an admitted request, whatever ended the attempt.
    ///
    /// Where the transport reaches the end itself it waits here before it
    /// returns the outcome to its caller. Where the caller let go first,
    /// this runs on a task of its own. Either may be cut short — by the
    /// caller going away while the transport waits, or by the runtime
    /// shutting down — so a watch that must finish something does it on a
    /// task it owns and waits for that.
    async fn over(self: Box<Self>, end: AttemptEnd);
}

/// A request as it leaves the machine, in the view a wrapper is given of
/// it: no credential header, and known transport credential values masked.
#[derive(Debug, Clone)]
pub struct LeavingRequest {
    /// The headers the request leaves with: the adapter's, with each one a
    /// wrapper set in place of any under that name.
    pub headers: HeaderMap,
    /// The body the request leaves with.
    pub body: Bytes,
    /// Whether `body` is bytes a wrapper answered in place of the
    /// adapter's. Where it is not, the adapter's own bytes leave, and
    /// `body` differs from them only where a credential value is masked.
    pub body_replaced: bool,
}

/// How an attempt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptEnd {
    pub reached: Reached,
    pub cause: EndCause,
}

/// How far an attempt had got when it ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reached {
    /// The wrapper had admitted the request and nothing had been handed to
    /// the network: nothing left the machine.
    Admission,
    /// The request had been handed to the network and no reply's head had
    /// arrived: some or all of it may have left.
    Dispatch,
    /// The reply's head had arrived.
    Reply,
}

impl Reached {
    /// Whether any of the request may have left the machine, as
    /// `ProviderError::CallStopped::sent` says of a stopped call.
    pub fn sent(self) -> bool {
        !matches!(self, Self::Admission)
    }
}

/// What ended an attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndCause {
    /// The reply's body was read to its end, past every reader.
    ReplyEnded,
    /// The transport refused what a wrapper answered — a protected header
    /// set, a change to bytes that hold a masked credential — and stopped
    /// the call with this reason.
    Refused {
        reason: String,
        target: RewriteTarget,
    },
    /// A wrapper stopped the call with this reason: its watch as the
    /// request was leaving, or its reader at some part of the reply.
    Stopped(String),
    /// The exchange with the endpoint failed: the request could not be
    /// sent, or the reply broke off.
    Failed(String),
    /// Whoever made the call let go of it before any of the above: it was
    /// cancelled or timed out above the transport, or, where nothing reads
    /// the reply ahead of the adapter, the adapter had what it needed
    /// before the body's end.
    Released,
}

/// The change the transport refused. A wrapper chain can use this to find
/// the revision that supplied the rejected value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RewriteTarget {
    RequestHeader(HeaderName),
    RequestBody,
    ReplyBody,
}

/// A watch with how far its attempt has got. It tells the watch the
/// attempt is over on the first end it is given and on no later one, and
/// tells it `Released` where it is dropped before any.
pub(super) struct Watched {
    watch: Option<Box<dyn AttemptWatch>>,
    reached: Reached,
    /// Once the request is on its way to the transport, whether the
    /// transport has been handed it: until then the attempt is still at
    /// [`Reached::Admission`].
    departure: Option<std::sync::Arc<super::Connecting>>,
    finished: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Watched {
    pub(super) fn new(watch: Option<Box<dyn AttemptWatch>>) -> Self {
        Self {
            watch,
            reached: Reached::Admission,
            departure: None,
            finished: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub(super) fn finished_flag(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        std::sync::Arc::clone(&self.finished)
    }

    /// Whether there is a watch still to be told the attempt is over.
    pub(super) fn is_watching(&self) -> bool {
        self.watch.is_some()
    }

    /// The attempt has got as far as `reached`.
    pub(super) fn reach(&mut self, reached: Reached) {
        self.reached = reached;
    }

    /// The request is on its way to the transport, which `departure` says
    /// has been handed it: the attempt reaches [`Reached::Dispatch`] then,
    /// and not before, however it ends.
    pub(super) fn dispatching(&mut self, departure: std::sync::Arc<super::Connecting>) {
        self.reached = Reached::Dispatch;
        self.departure = Some(departure);
    }

    /// How far the attempt has got.
    fn reached(&self) -> Reached {
        match (&self.departure, self.reached) {
            (Some(departure), Reached::Dispatch) if !departure.was_handed() => Reached::Admission,
            (_, reached) => reached,
        }
    }

    pub(super) async fn leaving(&mut self, request: &LeavingRequest) -> Result<(), CallStopped> {
        match &mut self.watch {
            Some(watch) => watch.leaving(request).await,
            None => Ok(()),
        }
    }

    /// Tell the watch the attempt is over, and wait for it.
    pub(super) async fn over(&mut self, cause: EndCause) {
        if let Some(watch) = self.watch.take() {
            watch
                .over(AttemptEnd {
                    reached: self.reached(),
                    cause,
                })
                .await;
        }
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        let Some(watch) = self.watch.take() else {
            return;
        };
        let cause = if self.finished.load(std::sync::atomic::Ordering::Acquire) {
            EndCause::ReplyEnded
        } else {
            EndCause::Released
        };
        let end = AttemptEnd {
            reached: self.reached(),
            cause,
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(watch.over(end));
            }
            Err(_) => tracing::warn!(
                ?end,
                "a provider attempt ended outside a runtime, so what watched it was not told"
            ),
        }
    }
}

#[cfg(test)]
mod tests;
