//! Work on one record that must not overlap: each piece reads what the piece
//! before it left. Work on another record goes on beside it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use uuid::Uuid;

/// The records with work under way or waiting, by id.
#[derive(Default)]
pub(crate) struct OneAtATime {
    records: Mutex<HashMap<Uuid, Weak<AsyncMutex<()>>>>,
}

impl OneAtATime {
    /// Wait until no other work on the record `id` is under way. Work on it
    /// that comes later waits for what this returns to be dropped.
    pub(crate) async fn take_turn(&self, id: Uuid) -> OwnedMutexGuard<()> {
        let turn = {
            let mut records = self.records.lock().unwrap_or_else(PoisonError::into_inner);
            match records.get(&id).and_then(Weak::upgrade) {
                Some(turn) => turn,
                None => {
                    records.retain(|_, turn| turn.strong_count() != 0);
                    let turn = Arc::new(AsyncMutex::new(()));
                    records.insert(id, Arc::downgrade(&turn));
                    turn
                }
            }
        };
        turn.lock_owned().await
    }
}
