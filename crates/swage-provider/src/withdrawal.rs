//! Whether whoever asked for a provider call still wants it.
//!
//! A stream's work runs on tasks of its own, layer under layer, and a task
//! learns that its caller went away only when it next sends or is next
//! polled. A request already handed to a wrapper could still leave in that
//! time. So each stream carries a token, a child of the one its caller
//! made it under, cancelled the moment the stream is dropped or the
//! caller's own token is cancelled, and [`crate::call_wrapper::send`] asks
//! it before anything leaves.

use std::future::Future;

use tokio_util::sync::CancellationToken;

tokio::task_local! {
    static WITHDRAWN: CancellationToken;
}

/// Make the provider calls `make` starts — a stream it opens, and every
/// request sent for it — withdrawn once `token` is cancelled, so that none
/// of them sends a request after it.
pub fn withdrawn_with<R>(token: &CancellationToken, make: impl FnOnce() -> R) -> R {
    WITHDRAWN.sync_scope(token.clone(), make)
}

/// A token for a call started here: cancelled with the one it was started
/// under, where there is one.
pub(crate) fn child_of_current() -> CancellationToken {
    WITHDRAWN
        .try_with(CancellationToken::child_token)
        .unwrap_or_default()
}

/// The token of the call running on this task, if any.
pub fn current() -> Option<CancellationToken> {
    WITHDRAWN.try_with(Clone::clone).ok()
}

/// Run `future` as the call `token` withdraws.
///
/// A plain function, not an `async fn`: an `async fn` would keep `future`
/// among its arguments beside the scope that runs it, and so hold it twice.
pub fn within<F: Future>(token: CancellationToken, future: F) -> impl Future<Output = F::Output> {
    WITHDRAWN.scope(token, future)
}
