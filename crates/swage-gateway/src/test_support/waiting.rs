//! Waiting on another task without asserting on its speed.

use std::time::Duration;

/// How long a test waits for something another task does before it calls
/// the wait a hang. It bounds a hang, not a speed: a test asserts on what
/// it waited for, never on how quickly it came, and a heavily loaded host
/// must never reach this bound.
pub(crate) const HANG_BOUND: Duration = Duration::from_secs(30);

/// Read `observe` until it reports what the test waits for, and return
/// that; `None` once [`HANG_BOUND`] has passed without it.
pub(crate) async fn observe_until<T>(mut observe: impl AsyncFnMut() -> Option<T>) -> Option<T> {
    let deadline = tokio::time::Instant::now() + HANG_BOUND;
    loop {
        if let Some(observed) = observe().await {
            return Some(observed);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
