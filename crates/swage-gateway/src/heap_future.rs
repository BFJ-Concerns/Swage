//! Awaiting a large future without giving it room in the awaiting frame.
//!
//! The function that polls an `async fn` holds a stack slot for every future
//! it awaits, built there before it moves into the state that carries it
//! across the await. In an unoptimised build none of those slots share
//! space, so an `async fn` with many awaits polls in a frame as large as all
//! its awaited futures put together, and that frame sits beneath everything
//! the function calls. `Box::pin(f(..))` still builds the future in the
//! awaiting frame before moving it to the heap; [`build`] builds it in a
//! frame of its own that is gone once the box is made, so the awaiting frame
//! keeps only the pointer.

use std::future::Future;
use std::pin::Pin;

/// The future `make` returns, built in this call's frame and pinned on the
/// heap. Await it where the future is kilobytes in size and the awaiting
/// function is itself large, as the turn coordinator is:
/// `heap_future::build(|| launch(state, plan)).await`.
#[inline(never)]
pub(crate) fn build<F: Future>(make: impl FnOnce() -> F) -> Pin<Box<F>> {
    Box::pin(make())
}
