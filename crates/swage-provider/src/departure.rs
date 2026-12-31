//! Whether a stream's request has left, known to its reader from before the
//! stream is read.
//!
//! A stream's adapter tells its reader of the request it is about to send in
//! a chunk (`StreamChunk::ProviderRequestHeld`), which a reader that stops
//! early may never read. So a reader that must know whichever way the stream
//! ends gives the departure itself, and the adapter's transport settles that
//! one.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use swage_core::RequestDeparture;

/// The departure a reader gave, until the stream's first request takes it.
type Given = Arc<Mutex<Option<RequestDeparture>>>;

tokio::task_local! {
    static GIVEN: Given;
    static TRANSLATED: Option<RequestDeparture>;
}

/// Have the first request sent for the stream `make` opens settle
/// `departure`.
pub fn departing_through<R>(departure: &RequestDeparture, make: impl FnOnce() -> R) -> R {
    GIVEN.sync_scope(Arc::new(Mutex::new(Some(departure.clone()))), make)
}

/// What the reader of the stream being opened gave, to carry onto the task
/// that sends its request.
pub(crate) struct Departing {
    given: Given,
    translated: Option<RequestDeparture>,
}

/// Observe a translated request leaving on any attempt of this stream.
/// Each attempt still has its own departure, which may end without sending.
pub fn watch_translation<R>(sent: &RequestDeparture, make: impl FnOnce() -> R) -> R {
    TRANSLATED.sync_scope(Some(sent.clone()), make)
}

pub(crate) fn translation_observer() -> Option<RequestDeparture> {
    TRANSLATED.try_with(Clone::clone).unwrap_or_default()
}

impl Departing {
    pub(crate) fn current() -> Self {
        Self {
            given: GIVEN.try_with(Arc::clone).unwrap_or_default(),
            translated: translation_observer(),
        }
    }

    pub(crate) fn carry<F: Future>(self, future: F) -> impl Future<Output = F::Output> {
        GIVEN.scope(self.given, TRANSLATED.scope(self.translated, future))
    }
}

/// The departure of the request about to be sent: the one the stream's
/// reader gave, for the first, and a new one for any other.
pub(crate) fn of_this_request() -> RequestDeparture {
    GIVEN
        .try_with(|given| given.lock().unwrap_or_else(PoisonError::into_inner).take())
        .ok()
        .flatten()
        .unwrap_or_default()
}
