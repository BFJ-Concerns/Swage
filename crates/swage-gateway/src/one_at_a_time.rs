//! Work on one thing, such as a record or a name, that must not overlap: each
//! piece reads what the piece before it left. Work on another goes on beside it.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

/// The things with work under way or waiting, by what tells one from another.
#[derive(Default)]
pub(crate) struct OneAtATime<K> {
    things: Mutex<HashMap<K, Weak<AsyncMutex<()>>>>,
}

impl<K: Eq + Hash> OneAtATime<K> {
    /// Wait until no other work on `thing` is under way. Work on it
    /// that comes later waits for what this returns to be dropped.
    pub(crate) async fn take_turn(&self, thing: K) -> OwnedMutexGuard<()> {
        let turn = {
            let mut things = self.things.lock().unwrap_or_else(PoisonError::into_inner);
            match things.get(&thing).and_then(Weak::upgrade) {
                Some(turn) => turn,
                None => {
                    things.retain(|_, turn| turn.strong_count() != 0);
                    let turn = Arc::new(AsyncMutex::new(()));
                    things.insert(thing, Arc::downgrade(&turn));
                    turn
                }
            }
        };
        turn.lock_owned().await
    }
}
