//! Delivery expiry processing for inter-agent messages.
//!
//! Durable messages have a configurable TTL. If the target agent is not
//! instantiated within the TTL, the message transitions to Failed with
//! "delivery timeout". Checked on gateway startup and periodically.

use std::sync::Arc;
use std::time::Duration;

use swage_storage::Storage;
use tokio_util::sync::CancellationToken;

/// Default message TTL: 24 hours.
pub const DEFAULT_MESSAGE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Default expiry check cadence: every 60 seconds.
pub const DEFAULT_EXPIRY_INTERVAL: Duration = Duration::from_secs(60);

/// Spawn a background task that periodically expires stale messages.
///
/// Runs once immediately on spawn, then every `interval`. Errors are logged
/// but do not stop the task — the next tick retries.
///
/// Returns a `JoinHandle` that can be used to abort the task on shutdown.
pub fn spawn_expiry_task(
    storage: Arc<dyn Storage>,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    spawn_expiry_task_until_cancelled(storage, interval, CancellationToken::new())
}

/// Spawn an expiry task that stops cooperatively when `shutdown` is cancelled.
pub fn spawn_expiry_task_until_cancelled(
    storage: Arc<dyn Storage>,
    interval: Duration,
    shutdown: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        // Skip missed ticks rather than bursting — a background cleanup task
        // doesn't need to catch up; the next tick covers all expired messages.
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                () = shutdown.cancelled() => break,
                _ = ticker.tick() => {}
            }

            match storage.expire_due_messages().await {
                Ok(0) => {} // Nothing to expire — common case, no log noise.
                Ok(count) => {
                    tracing::info!(count, "expired stale agent messages");
                }
                Err(e) => {
                    tracing::warn!(error = %e, "failed to expire stale agent messages");
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_core::MessageKind;
    use swage_storage::SqliteStorage;
    use swage_storage::model::NewAgentMessage;

    #[tokio::test(flavor = "multi_thread")]
    async fn expire_with_zero_ttl() {
        let storage: Arc<dyn Storage> = Arc::new(SqliteStorage::in_memory().unwrap());

        storage
            .create_agent_message(NewAgentMessage {
                topic_id: None,
                lifetime_secs: 0,
                sender_agent_id: "a".into(),
                recipient_agent_id: "b".into(),
                kind: MessageKind::Delegate,
                correlation_id: None,
                payload: serde_json::json!({}),
            })
            .await
            .unwrap();

        let count = storage.expire_due_messages().await.unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn expire_with_long_ttl_skips() {
        let storage: Arc<dyn Storage> = Arc::new(SqliteStorage::in_memory().unwrap());

        storage
            .create_agent_message(NewAgentMessage {
                topic_id: None,
                lifetime_secs: DEFAULT_MESSAGE_TTL.as_secs(),
                sender_agent_id: "a".into(),
                recipient_agent_id: "b".into(),
                kind: MessageKind::Delegate,
                correlation_id: None,
                payload: serde_json::json!({}),
            })
            .await
            .unwrap();

        // 24-hour TTL — message was just created, should not expire.
        let count = storage.expire_due_messages().await.unwrap();
        assert_eq!(count, 0);
    }
}
