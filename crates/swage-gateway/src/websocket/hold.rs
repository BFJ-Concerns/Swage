//! Which view holds each conversation.
//!
//! One view holds a conversation's socket at a time
//! ([`swage_protocol::client::websocket`]). A view takes the hold when its
//! socket is admitted and lets it go when the socket ends, however it ends.
//! A socket that arrives while the conversation is held cannot tell, from
//! the hold alone, a view that is there from one whose connection died
//! without closing, so it asks: the holder is sent a heartbeat at once, and
//! the frame it answers with is the sign that it is there.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// The conversations held by a view, and by which.
#[derive(Clone, Default)]
pub struct ViewHolds {
    held: Arc<Mutex<HashMap<Uuid, Arc<Hold>>>>,
}

struct Hold {
    /// The name the holder gives itself, where it gave one.
    view: Option<Uuid>,
    /// Has the holder's socket sent a heartbeat now.
    ask: mpsc::UnboundedSender<()>,
    /// Counts the frames heard from the holder.
    heard: watch::Sender<u64>,
    /// Cancelled when the holder lets go.
    let_go: CancellationToken,
}

impl ViewHolds {
    /// Take the hold on `session_id` for a view, by the name it gives itself
    /// in `view`. Where another view has it, that view is returned to be
    /// asked whether it is there.
    ///
    /// The receiver yields once for each heartbeat the holder's socket is to
    /// send beyond its schedule: [`HeldConversation::ask`] and a contending
    /// socket's [`Holder::is_there`] both feed it.
    pub fn take(
        &self,
        session_id: Uuid,
        view: Option<Uuid>,
    ) -> Result<(HeldConversation, mpsc::UnboundedReceiver<()>), Holder> {
        let mut held = self.lock();
        if let Some(hold) = held.get(&session_id) {
            return Err(Holder(Arc::clone(hold)));
        }
        let (ask, asked) = mpsc::unbounded_channel();
        let hold = Arc::new(Hold {
            view,
            ask,
            heard: watch::Sender::new(0),
            let_go: CancellationToken::new(),
        });
        held.insert(session_id, Arc::clone(&hold));
        Ok((
            HeldConversation {
                holds: self.clone(),
                session_id,
                hold,
            },
            asked,
        ))
    }

    /// Whether a view holds `session_id`.
    pub fn holds(&self, session_id: Uuid) -> bool {
        self.lock().contains_key(&session_id)
    }

    /// The view that holds `session_id`, where one does and gave a name.
    pub fn view_of(&self, session_id: Uuid) -> Option<Uuid> {
        self.lock().get(&session_id).and_then(|hold| hold.view)
    }

    /// The conversations a view holds.
    pub fn sessions(&self) -> HashSet<Uuid> {
        self.lock().keys().copied().collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, Arc<Hold>>> {
        // The map is only ever read or changed whole under the lock, so a
        // panic elsewhere leaves nothing half-written behind it.
        self.held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// A view's hold on a conversation, let go when this is dropped: at the end
/// of the socket's task, whether it returns, panics or is cancelled.
pub struct HeldConversation {
    holds: ViewHolds,
    session_id: Uuid,
    hold: Arc<Hold>,
}

impl HeldConversation {
    /// Have the view's socket sent a heartbeat now.
    pub(crate) fn ask(&self) {
        let _ = self.hold.ask.send(());
    }

    /// The view was heard from.
    pub(crate) fn heard(&self) {
        self.hold.heard.send_modify(|frames| {
            *frames = frames.wrapping_add(1);
        });
    }
}

impl Drop for HeldConversation {
    fn drop(&mut self) {
        self.holds.lock().remove(&self.session_id);
        self.hold.let_go.cancel();
    }
}

/// The view that holds a conversation another socket asked for.
pub struct Holder(Arc<Hold>);

impl Holder {
    /// Ask the holder for a sign that it is there, and wait for the answer:
    /// `true` once a frame is heard from it, `false` once it has let go of
    /// the conversation. A holder that does neither is let go by its own
    /// socket when it has been silent for the gateway's limit, so the wait
    /// ends.
    pub(crate) async fn is_there(&self) -> bool {
        let mut heard = self.0.heard.subscribe();
        let _ = self.0.ask.send(());
        tokio::select! {
            biased;
            _ = self.0.let_go.cancelled() => false,
            frame = heard.changed() => frame.is_ok(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn a_conversation_is_held_by_one_view_until_that_view_lets_go() {
        let holds = ViewHolds::default();
        let session_id = Uuid::new_v4();

        let (held, _asked) = holds.take(session_id, None).ok().expect("free to take");
        assert!(holds.holds(session_id));
        assert!(
            holds.take(session_id, None).is_err(),
            "held by the first view"
        );
        assert!(
            holds.take(Uuid::new_v4(), None).is_ok(),
            "another conversation is free"
        );

        drop(held);
        assert!(!holds.holds(session_id));
        assert!(holds.take(session_id, None).is_ok());
    }

    #[tokio::test]
    async fn a_held_conversation_names_the_view_that_holds_it() {
        let holds = ViewHolds::default();
        let (session_id, view) = (Uuid::new_v4(), Uuid::new_v4());
        assert_eq!(holds.view_of(session_id), None);

        let (held, _asked) = holds.take(session_id, Some(view)).ok().unwrap();
        assert_eq!(holds.view_of(session_id), Some(view));

        drop(held);
        assert_eq!(holds.view_of(session_id), None);
    }

    #[tokio::test]
    async fn asking_a_holder_sends_it_a_heartbeat_and_waits_for_a_frame() {
        let holds = ViewHolds::default();
        let session_id = Uuid::new_v4();
        let (held, mut asked) = holds.take(session_id, None).ok().unwrap();
        // A frame heard before anybody asked says nothing of the holder now.
        held.heard();
        let holder = holds.take(session_id, None).err().unwrap();

        let answer = tokio::spawn(async move { holder.is_there().await });
        tokio::time::timeout(Duration::from_secs(5), asked.recv())
            .await
            .expect("the holder is asked")
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!answer.is_finished(), "no answer until the holder is heard");

        held.heard();
        assert!(answer.await.unwrap());
    }

    #[tokio::test]
    async fn a_holder_that_lets_go_is_not_there() {
        let holds = ViewHolds::default();
        let session_id = Uuid::new_v4();
        let (held, _asked) = holds.take(session_id, None).ok().unwrap();
        let holder = holds.take(session_id, None).err().unwrap();

        let answer = tokio::spawn(async move { holder.is_there().await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(held);

        assert!(!answer.await.unwrap());
        assert!(
            holds.take(session_id, None).is_ok(),
            "free for the socket that asked"
        );
    }
}
