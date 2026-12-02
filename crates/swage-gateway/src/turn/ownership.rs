//! Ownership of a session from its durable turn claim through terminal delivery.
//! A claim holds only this session's lock across creation of the pending row.
//! The turn then owns the slot while admission, execution and delivery await.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as IndexLock, Weak};

use swage_storage::TurnState;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Default)]
pub(crate) struct TurnOwnership {
    sessions: IndexLock<HashMap<Uuid, Weak<Mutex<Slot>>>>,
}

impl TurnOwnership {
    pub fn session(&self, id: Uuid) -> SessionTurns {
        let mut sessions = self.sessions.lock().expect("turn ownership index poisoned");
        let slot = sessions
            .get(&id)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                sessions.retain(|_, slot| slot.strong_count() != 0);
                let slot = Arc::new(Mutex::new(Slot::Available(None)));
                sessions.insert(id, Arc::downgrade(&slot));
                slot
            });
        SessionTurns { id, slot }
    }
}

enum Slot {
    Available(Option<Uuid>),
    Running {
        turn_id: Uuid,
        token: CancellationToken,
        stop_requested: bool,
    },
    Ending,
}

#[derive(Clone)]
pub(crate) struct SessionTurns {
    id: Uuid,
    slot: Arc<Mutex<Slot>>,
}

impl SessionTurns {
    /// Reserve this session while creating or draining its durable turn.
    /// Dropping an unused claim leaves the queue and previous permission intact.
    pub async fn claim(&self) -> Option<TurnClaim> {
        let slot = self.slot.clone().lock_owned().await;
        matches!(*slot, Slot::Available(_)).then(|| TurnClaim {
            session: self.clone(),
            slot,
        })
    }

    /// Stop wins until the owner has selected its terminal state. An
    /// acknowledged Stop keeps the queue standing even if admission then fails.
    pub async fn stop(&self) -> Option<Uuid> {
        let mut slot = self.slot.lock().await;
        let Slot::Running {
            turn_id,
            token,
            stop_requested,
        } = &mut *slot
        else {
            return None;
        };
        *stop_requested = true;
        token.cancel();
        Some(*turn_id)
    }
}

pub(crate) struct TurnClaim {
    session: SessionTurns,
    slot: OwnedMutexGuard<Slot>,
}

impl TurnClaim {
    pub fn session_id(&self) -> Uuid {
        self.session.id
    }

    pub fn start(mut self, turn_id: Uuid, token: CancellationToken) -> OwnedTurn {
        *self.slot = Slot::Running {
            turn_id,
            token: token.clone(),
            stop_requested: false,
        };
        OwnedTurn {
            session: self.session,
            turn_id,
            token,
        }
    }
}

/// Unique authority to settle the claimed turn. Its token is shared with
/// execution and shutdown, while only a person's Stop sets stop_requested.
pub(crate) struct OwnedTurn {
    session: SessionTurns,
    turn_id: Uuid,
    token: CancellationToken,
}

/// Identity and state used for both the terminal write and its live events.
pub(crate) struct TurnEnding {
    pub session_id: Uuid,
    pub turn_id: Uuid,
    pub state: TurnState,
}

impl OwnedTurn {
    pub fn id(&self) -> Uuid {
        self.turn_id
    }

    pub fn cancellation(&self) -> &CancellationToken {
        &self.token
    }

    /// Decide the ending before its first terminal write. Deliver all of its
    /// events inside publish. Once they reach listeners, a new submission can
    /// claim the session even while the old turn is still observing turn_end.
    pub async fn finish<E>(
        self,
        proposed: TurnState,
        publish: impl AsyncFnOnce(TurnEnding) -> Result<(), E>,
    ) -> Result<Option<DrainPermission>, E> {
        assert!(proposed.is_terminal());
        let state = {
            let mut slot = self.session.slot.lock().await;
            let Slot::Running { stop_requested, .. } = *slot else {
                unreachable!("only the owner can finish its turn")
            };
            *slot = Slot::Ending;
            if stop_requested && proposed != TurnState::Interrupted {
                TurnState::Cancelled
            } else {
                proposed
            }
        };
        let drains = crate::turn_queue::drains_queue_after(state.clone());
        let result = publish(TurnEnding {
            session_id: self.session.id,
            turn_id: self.turn_id,
            state,
        })
        .await;
        *self.session.slot.lock().await = Slot::Available(Some(self.turn_id));
        result?;
        Ok(drains.then_some(DrainPermission {
            session: self.session,
            turn_id: self.turn_id,
        }))
    }
}

/// Single-use authority to claim a successor after this particular ending.
pub(crate) struct DrainPermission {
    session: SessionTurns,
    turn_id: Uuid,
}

impl DrainPermission {
    /// Keep the comparison and the durable drain inside one claim. A newer
    /// owner invalidates this permission even after that owner has left.
    pub async fn claim(self) -> Option<TurnClaim> {
        let slot = self.session.slot.clone().lock_owned().await;
        matches!(*slot, Slot::Available(Some(id)) if id == self.turn_id).then_some(TurnClaim {
            session: self.session,
            slot,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::{TurnInput, cancel_turn, claim_person_turn, tests::make_state_with_session};
    use swage_core::GatewayError;
    use swage_protocol::client::{turn::MessageAttachment, websocket::ServerEvent};
    use swage_storage::{MessageOrigin, NewQueuedTurnInput};

    #[tokio::test]
    async fn a_completed_owner_cannot_drain_past_a_stop_during_admission() {
        let (state, session_id) = make_state_with_session(vec![]).await;
        let submit = |text| {
            let state = &state;
            async move { claim_person_turn(state, session_id, None, &TurnInput::text(text)).await }
        };
        let (first, owner) = submit("first").await.unwrap();
        let delayed_drain = owner
            .finish(TurnState::Completed, async |ending| {
                state
                    .storage
                    .update_turn_state(ending.turn_id, ending.state)
                    .await?;
                assert!(matches!(
                    submit("while delivering").await,
                    Err(GatewayError::TurnInProgress { .. })
                ));
                Ok::<_, GatewayError>(())
            })
            .await
            .unwrap()
            .unwrap();

        // turn_end can still be observing the completion as another request
        // enters admission. Its Stop is acknowledged before admission refuses.
        let second_input = TurnInput::with_attachments(
            "second",
            vec![MessageAttachment::ImageUrl {
                url: "ftp://example.test/a.png".into(),
            }],
        );
        let (second, owner) = claim_person_turn(&state, session_id, None, &second_input)
            .await
            .unwrap();
        assert_ne!(first.id, second.id);
        assert_eq!(owner.id(), second.id);
        let queued = state
            .storage
            .enqueue_turn_input(NewQueuedTurnInput {
                session_id,
                thread_id: second.thread_id,
                origin: MessageOrigin::User,
                content: "leave queued".into(),
                client_id: None,
                requested_model: None,
                attachments: vec![],
                attended: true,
                delivery_targets: vec![],
                channel_message_ids: vec![],
                schedule_run_id: None,
            })
            .await
            .unwrap();
        let (listener, mut events) = tokio::sync::mpsc::unbounded_channel();
        state.listen_to_session(session_id, listener).await;
        cancel_turn(&state, session_id).await.unwrap();
        assert!(owner.cancellation().is_cancelled());
        let refusal = crate::turn::admit_attachments(
            &state,
            &state.active_config(),
            session_id,
            &second_input.attachments,
        )
        .await
        .expect_err("admission refused the attachment");
        let permission = owner
            .finish(TurnState::Failed, async |ending| {
                assert_eq!((ending.session_id, ending.turn_id), (session_id, second.id));
                let event = match ending.state {
                    TurnState::Cancelled => ServerEvent::Cancelled {
                        turn_id: ending.turn_id,
                    },
                    TurnState::Failed => {
                        let (code, message) = crate::websocket::classify_gateway_error(&refusal);
                        ServerEvent::TurnFailed {
                            turn_id: ending.turn_id,
                            code,
                            message,
                        }
                    }
                    other => panic!("unexpected admission outcome {other}"),
                };
                state
                    .storage
                    .update_turn_state(ending.turn_id, ending.state)
                    .await?;
                state.send_to_session(ending.session_id, &event).await;
                Ok::<_, GatewayError>(())
            })
            .await
            .unwrap();
        assert_eq!(
            state
                .storage
                .get_turn(second.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            TurnState::Cancelled
        );
        assert!(permission.is_none());
        assert!(delayed_drain.claim().await.is_none());
        assert!(
            matches!(events.try_recv(), Ok(ServerEvent::Cancelled { turn_id }) if turn_id == second.id)
        );
        assert_eq!(
            state
                .storage
                .list_queued_turn_inputs(session_id)
                .await
                .unwrap(),
            [queued]
        );
    }
}
