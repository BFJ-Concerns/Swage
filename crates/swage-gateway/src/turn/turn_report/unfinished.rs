//! The context reports an earlier gateway was stopped before finishing.
//!
//! A value registered as a secret while a turn runs is taken out of what is
//! stored of its report by the report's next write, and a turn's ending and
//! the last write after it see to the rest. A gateway that stops in between
//! leaves the value there for the next one, which may not know it yet: a
//! login kept in the person's own password store is read beside the start,
//! and a locked store gives it only when something next asks for it.

use std::sync::Arc;

use swage_storage::{ReportUpdate, Storage};
use tokio::sync::watch;
use uuid::Uuid;

use crate::secret::SecretManager;

/// The reports left unfinished, until each has been masked of every stored
/// login. Those still here as this gateway stops are the next one's.
pub(crate) struct UnfinishedReports {
    storage: Arc<dyn Storage>,
    secrets: Arc<SecretManager>,
    registered: watch::Receiver<()>,
    turns: Vec<Uuid>,
}

impl UnfinishedReports {
    /// Those in the store, masked of what is known now. Asked for before any
    /// turn of this gateway's own begins.
    pub(crate) async fn left_by_the_last_run(
        storage: Arc<dyn Storage>,
        secrets: Arc<SecretManager>,
    ) -> Self {
        let turns = storage.unfinished_snapshots().await.unwrap_or_else(|error| {
            tracing::warn!(%error, "the context reports an earlier run left unfinished could not be listed; the next start looks again");
            Vec::new()
        });
        let registered = storage.registered_secret_values().changes();
        let mut left = Self {
            storage,
            secrets,
            registered,
            turns,
        };
        left.mask().await;
        left
    }

    /// Mask them again as further values become known, until none is left.
    pub(crate) async fn finish(mut self) {
        while !self.turns.is_empty() {
            if self.registered.changed().await.is_err() {
                return;
            }
            self.mask().await;
        }
    }

    async fn mask(&mut self) {
        if self.turns.is_empty() {
            return;
        }
        // Asked before the reports are masked, so that whatever was read by
        // then is taken out of them.
        let known = self.secrets.has_read_every_login().await;
        for turn_id in std::mem::take(&mut self.turns) {
            let nothing_new = ReportUpdate::default();
            let masked = if known {
                self.storage.finish_snapshot(turn_id, nothing_new).await
            } else {
                self.storage.update_snapshot(turn_id, nothing_new).await
            };
            if let Err(error) = &masked {
                tracing::warn!(%turn_id, %error, "a context report left unfinished could not be masked");
            }
            if !known || masked.is_err() {
                self.turns.push(turn_id);
            }
        }
    }
}
