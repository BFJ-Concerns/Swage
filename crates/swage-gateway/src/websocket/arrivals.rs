//! The messages people have sent that the gateway is still taking in.
//!
//! A message read off a socket is in neither its conversation's transcript
//! nor its queue until the gateway has claimed a turn for it, or a place
//! behind one, and written it down. Hooks and a busy store can hold that up
//! for a while, and the socket it came on may be gone by then. The
//! conversation's record names these messages, so that a view that knows it
//! sent one is not told by the record that it never arrived.

use std::sync::{Arc, Mutex};

use uuid::Uuid;

/// The messages being taken in, by conversation and the client id each was
/// sent with. One is listed once for each part of the gateway handling it.
#[derive(Clone, Default)]
pub struct Arrivals {
    arriving: Arc<Mutex<Vec<(Uuid, Uuid)>>>,
}

impl Arrivals {
    /// List `client_id` as arriving in `session_id` until the returned value
    /// is dropped, however what was taking it in ends.
    pub(crate) fn take_in(&self, session_id: Uuid, client_id: Uuid) -> Arrival {
        let message = (session_id, client_id);
        self.lock().push(message);
        Arrival {
            arrivals: self.clone(),
            message,
        }
    }

    /// The client ids of the messages arriving in `session_id`, each once.
    pub(crate) fn of(&self, session_id: Uuid) -> Vec<Uuid> {
        let mut arriving = Vec::new();
        for (session, client_id) in self.lock().iter() {
            if *session == session_id && !arriving.contains(client_id) {
                arriving.push(*client_id);
            }
        }
        arriving
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<(Uuid, Uuid)>> {
        // The list is only ever read or changed whole under the lock, so a
        // panic elsewhere leaves nothing half-written behind it.
        self.arriving
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// A message being taken in, listed until this is dropped.
pub(crate) struct Arrival {
    arrivals: Arrivals,
    message: (Uuid, Uuid),
}

impl Drop for Arrival {
    fn drop(&mut self) {
        let mut arriving = self.arrivals.lock();
        if let Some(index) = arriving.iter().position(|message| *message == self.message) {
            arriving.swap_remove(index);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_is_listed_until_every_part_of_the_gateway_is_done_with_it() {
        let arrivals = Arrivals::default();
        let (session_id, client_id) = (Uuid::new_v4(), Uuid::new_v4());

        let read = arrivals.take_in(session_id, client_id);
        let turn = arrivals.take_in(session_id, client_id);
        assert_eq!(arrivals.of(session_id), [client_id]);
        assert!(arrivals.of(Uuid::new_v4()).is_empty());

        drop(read);
        assert_eq!(arrivals.of(session_id), [client_id]);
        drop(turn);
        assert!(arrivals.of(session_id).is_empty());
    }
}
