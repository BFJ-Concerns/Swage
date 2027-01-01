//! Ownership of a session from its durable turn claim through terminal delivery.
//! A claim holds only this session's lock across creation of the pending row.
//! The turn then owns the slot while admission, execution and delivery await.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex as IndexLock, Weak};

use swage_protocol::client::conversation::ProviderFailure;
use swage_storage::TurnState;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Default)]
pub(crate) struct TurnOwnership {
    sessions: IndexLock<HashMap<Uuid, Weak<Mutex<Slot>>>>,
    stopped: StoppedSlots,
    /// Sessions a test holds as a running turn would (`AppState::occupy_session`).
    #[cfg(any(test, feature = "test-fixtures"))]
    occupied: tokio::sync::Mutex<HashMap<Uuid, OwnedTurn>>,
}

/// The slots of sessions whose last turn was stopped, held so that
/// `SessionTurns::claim_arrival` still knows of that Stop once nothing else
/// holds the slot. A session leaves when its next turn starts.
type StoppedSlots = Arc<IndexLock<HashMap<Uuid, Arc<Mutex<Slot>>>>>;

/// A turn holding its session, as shutdown and the session listings see it.
pub(crate) struct HeldTurn {
    pub session_id: Uuid,
    pub turn_id: Uuid,
    pub token: CancellationToken,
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
        SessionTurns {
            id,
            slot,
            stopped: self.stopped.clone(),
        }
    }

    pub fn forget_stopped(&self, id: Uuid) {
        self.stopped
            .lock()
            .expect("stopped sessions poisoned")
            .remove(&id);
    }

    /// Every session whose turn is running or still delivering its ending.
    pub async fn held(&self) -> Vec<HeldTurn> {
        let slots: Vec<(Uuid, Arc<Mutex<Slot>>)> = self
            .sessions
            .lock()
            .expect("turn ownership index poisoned")
            .iter()
            .filter_map(|(id, slot)| slot.upgrade().map(|slot| (*id, slot)))
            .collect();
        let mut held = Vec::new();
        for (session_id, slot) in slots {
            if let Slot::Running { turn_id, token, .. } | Slot::Ending { turn_id, token, .. } =
                &*slot.lock().await
            {
                held.push(HeldTurn {
                    session_id,
                    turn_id: *turn_id,
                    token: token.clone(),
                });
            }
        }
        held
    }

    /// The sessions `held` lists, by id.
    pub async fn held_sessions(&self) -> std::collections::HashSet<Uuid> {
        self.held()
            .await
            .into_iter()
            .map(|held| held.session_id)
            .collect()
    }
}

#[derive(Clone)]
pub(super) struct TurnFailure {
    pub reason: String,
    pub inbound_veto: bool,
    pub provider_failure: Option<ProviderFailure>,
}

enum Slot {
    /// Free, naming the turn that last released it: only that turn's
    /// drain permission may claim it before anything else does.
    Available(Option<Released>),
    Running {
        turn_id: Uuid,
        token: CancellationToken,
        /// Withdraws the turn's provider calls; a child of `token`, which
        /// a Stop cancels first.
        withdrawal: CancellationToken,
        /// Cancelled by a Stop of this turn, or of one it works for, before
        /// `token` is, and by nothing else that ends a turn.
        stopped: CancellationToken,
        /// Who asked for the Stop, in the words its questions are settled
        /// with, once one is accepted.
        stop_requested: Option<Cow<'static, str>>,
        /// An accepted interrupt has already reserved the next message.
        interrupted_for_message: bool,
        /// When the conversation was last stopped while this turn ran.
        stopped_at: Option<chrono::DateTime<chrono::Utc>>,
        /// Whether new work arrived after that Stop while this turn still held
        /// the session.
        arrived_after_stop: bool,
    },
    /// The owner has chosen its terminal state and is delivering it. Stop
    /// no longer changes it; the session is not yet free.
    Ending {
        turn_id: Uuid,
        token: CancellationToken,
        state: TurnState,
        failure: Option<TurnFailure>,
        interrupted_for_message: bool,
        /// The conversation was stopped since, so its queue stands unless new
        /// work arrives after it.
        queue_held: bool,
        /// When the conversation was last stopped while this turn held the
        /// session.
        stopped_at: Option<chrono::DateTime<chrono::Utc>>,
        /// Whether new work arrived after that Stop while this turn still held
        /// the session.
        arrived_after_stop: bool,
    },
}

/// How the turn that last held a session let it go.
#[derive(Clone, Copy)]
struct Released {
    turn_id: Uuid,
    /// Whether the session goes to the queue: not after a Stop, whether it
    /// ended the turn or came as the turn was ending, unless new work arrived
    /// after that Stop.
    drains: bool,
    /// When the conversation was last stopped on or after this turn.
    stopped_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Clone)]
pub(crate) struct SessionTurns {
    id: Uuid,
    slot: Arc<Mutex<Slot>>,
    stopped: StoppedSlots,
}

pub(crate) fn interrupt_missed() -> swage_core::GatewayError {
    swage_core::GatewayError::ValidationError(
        "That turn has ended or is stopping. Your message was not sent. You can send it again."
            .into(),
    )
}

impl SessionTurns {
    /// Reserve this session while creating or draining its durable turn.
    /// Dropping an unused claim leaves the queue and previous permission intact.
    pub async fn claim(&self) -> Option<TurnClaim> {
        self.claim_or_holder().await.ok()
    }

    /// Claim this session as `claim` does, or name the turn holding it.
    pub async fn claim_or_holder(&self) -> Result<TurnClaim, Uuid> {
        let slot = self.slot.clone().lock_owned().await;
        match &*slot {
            Slot::Available(_) => Ok(TurnClaim {
                session: self.clone(),
                slot,
            }),
            Slot::Running { turn_id, .. } | Slot::Ending { turn_id, .. } => Err(*turn_id),
        }
    }

    /// Claim this session as `claim` does, once the turn holding it has let it
    /// go; `None` where `cancel` fires first.
    pub async fn claim_when_free(&self, cancel: &CancellationToken) -> Option<TurnClaim> {
        loop {
            if let Some(claim) = self.claim().await {
                return Some(claim);
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => return None,
                () = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
            }
        }
    }

    /// The turn holding this session, running or delivering its ending.
    pub async fn holder(&self) -> Option<Uuid> {
        match &*self.slot.lock().await {
            Slot::Available(_) => None,
            Slot::Running { turn_id, .. } | Slot::Ending { turn_id, .. } => Some(*turn_id),
        }
    }

    /// Whether input just committed to the queue should start its drain.
    /// Not while a turn holds the session: that turn's ending hands the
    /// queue on. Input that found a turn holding the session
    /// (`found_holding`) waits, as the queue does, when the session's last
    /// ending was a Stop: it was asked before that Stop. Input that found the
    /// session free starts the drain, which takes whatever stands before it.
    #[cfg(test)]
    pub async fn claim_arrival(&self, found_holding: Option<Uuid>) -> Option<TurnClaim> {
        self.claim_arrival_at(found_holding, None).await
    }

    /// As [`Self::claim_arrival`], also telling the session when new work
    /// (`wakes_after_stop`) arrived so work sent after a Stop still runs once
    /// the stopped or ending turn lets go, or immediately if it has already
    /// let go.
    pub async fn claim_arrival_at(
        &self,
        found_holding: Option<Uuid>,
        wakes_after_stop: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Option<TurnClaim> {
        let mut slot = self.slot.clone().lock_owned().await;
        match &mut *slot {
            Slot::Running {
                stopped_at: Some(stopped),
                arrived_after_stop,
                ..
            }
            | Slot::Ending {
                stopped_at: Some(stopped),
                arrived_after_stop,
                ..
            } => {
                if wakes_after_stop.is_some_and(|at| at > *stopped) {
                    *arrived_after_stop = true;
                }
                None
            }
            Slot::Available(released)
                if found_holding.is_none()
                    || released.is_none_or(|released| {
                        released.drains
                            || released
                                .stopped_at
                                .zip(wakes_after_stop)
                                .is_some_and(|(stopped, at)| at > stopped)
                    }) =>
            {
                Some(TurnClaim {
                    session: self.clone(),
                    slot,
                })
            }
            _ => None,
        }
    }

    /// Stop wins until the owner has selected its terminal state. An
    /// acknowledged Stop keeps the queue standing even if admission then fails.
    /// The turn's provider calls are withdrawn first, so no request leaves
    /// after the Stop is accepted. `record_stop` runs next, before the turn's
    /// cancellation is signalled, so each question the turn is waiting on is
    /// settled with the Stop's reason before the turn's own cancellation can
    /// settle it with another. The owner waits under the slot lock, so it
    /// settles the turn after both.
    pub async fn stop(
        &self,
        reason: Cow<'static, str>,
        record_stop: impl AsyncFnOnce(Uuid),
    ) -> Option<Uuid> {
        self.stop_only(None, reason, record_stop).await
    }

    /// Stop this session's turn as `stop` does, where it is `only` or no turn
    /// is named. A Stop that names none is of the whole conversation: where its
    /// turn is ending or has just ended, what waits in the queue goes on
    /// waiting, as it does after a Stop of a running turn.
    pub async fn stop_only(
        &self,
        only: Option<Uuid>,
        reason: Cow<'static, str>,
        record_stop: impl AsyncFnOnce(Uuid),
    ) -> Option<Uuid> {
        self.stop_only_at(only, reason, chrono::Utc::now(), record_stop)
            .await
    }

    /// As [`Self::stop_only`], using `at` as the time of a whole-conversation
    /// Stop so live arrivals compare against the same instant the store keeps.
    pub async fn stop_only_at(
        &self,
        only: Option<Uuid>,
        reason: Cow<'static, str>,
        at: chrono::DateTime<chrono::Utc>,
        record_stop: impl AsyncFnOnce(Uuid),
    ) -> Option<Uuid> {
        let mut slot = self.slot.lock().await;
        self.stop_locked(&mut slot, only, reason, at, record_stop)
            .await
    }

    /// Hold the same slot as Stop through acceptance. Nothing can replace
    /// this turn between the target check and cancellation. A failed write
    /// leaves it running and a second interrupt cannot reserve another row.
    pub async fn interrupt<T>(
        &self,
        target: Uuid,
        reserve: impl Future<Output = Result<T, swage_core::GatewayError>>,
        record_stop: impl AsyncFnOnce(Uuid),
    ) -> Result<T, swage_core::GatewayError> {
        let mut slot = self.slot.lock().await;
        let Slot::Running {
            turn_id,
            stop_requested: None,
            token,
            interrupted_for_message,
            ..
        } = &mut *slot
        else {
            return Err(interrupt_missed());
        };
        if *turn_id != target || token.is_cancelled() {
            return Err(interrupt_missed());
        }
        let queued = reserve.await?;
        *interrupted_for_message = true;
        self.stop_locked(
            &mut slot,
            Some(target),
            super::STOPPED_BY_PERSON.into(),
            chrono::Utc::now(),
            record_stop,
        )
        .await;
        Ok(queued)
    }

    async fn stop_locked(
        &self,
        slot: &mut Slot,
        only: Option<Uuid>,
        reason: Cow<'static, str>,
        at: chrono::DateTime<chrono::Utc>,
        record_stop: impl AsyncFnOnce(Uuid),
    ) -> Option<Uuid> {
        let whole_conversation = only.is_none();
        let Slot::Running {
            turn_id,
            token,
            withdrawal,
            stopped,
            stop_requested,
            interrupted_for_message,
            stopped_at,
            arrived_after_stop,
        } = slot
        else {
            if whole_conversation {
                self.hold_queue(slot, at);
            }
            return None;
        };
        if only.is_some_and(|only| only != *turn_id) {
            return None;
        }
        if whole_conversation {
            *interrupted_for_message = false;
        }
        *stopped_at = Some(at);
        *arrived_after_stop = false;
        tracing::info!(session_id = %self.id, %turn_id, "turn stop accepted");
        *stop_requested = Some(reason);
        stopped.cancel();
        withdrawal.cancel();
        record_stop(*turn_id).await;
        token.cancel();
        Some(*turn_id)
    }

    /// Leave the queue standing when the turn that is ending, or has just
    /// ended, hands the session on, unless new work arrives after `at`.
    fn hold_queue(&self, slot: &mut Slot, at: chrono::DateTime<chrono::Utc>) {
        match slot {
            Slot::Ending {
                queue_held,
                stopped_at,
                arrived_after_stop,
                ..
            } => {
                *queue_held = true;
                *stopped_at = Some(at);
                *arrived_after_stop = false;
            }
            Slot::Available(Some(released)) => {
                let released = Released {
                    drains: false,
                    stopped_at: Some(at),
                    ..*released
                };
                self.record_release(slot, released);
            }
            Slot::Available(None) | Slot::Running { .. } => {}
        }
    }

    /// Who stopped `turn_id`, where a Stop did, read after that Stop has
    /// recorded its questions.
    pub async fn stop_reason(&self, turn_id: Uuid) -> Option<Cow<'static, str>> {
        match &*self.slot.lock().await {
            Slot::Running {
                turn_id: running,
                stop_requested,
                ..
            } if *running == turn_id => stop_requested.clone(),
            _ => None,
        }
    }

    /// Whether `turn_id` holds this session and ends as stopped: a Stop of it
    /// was accepted, or its ending is chosen and still to be written.
    pub async fn is_stopping(&self, turn_id: Uuid) -> bool {
        match &*self.slot.lock().await {
            Slot::Running {
                turn_id: running,
                stop_requested,
                ..
            } => *running == turn_id && stop_requested.is_some(),
            Slot::Ending {
                turn_id: ending,
                state,
                ..
            } => *ending == turn_id && *state == TurnState::Cancelled,
            Slot::Available(_) => false,
        }
    }

    /// What a Stop of `turn_id` cancels, for work handed on by it to be
    /// stopped with it; a fresh token where the turn no longer runs.
    pub async fn stopped_with(&self, turn_id: Uuid) -> CancellationToken {
        match &*self.slot.lock().await {
            Slot::Running {
                turn_id: running,
                stopped,
                ..
            } if *running == turn_id => stopped.child_token(),
            _ => CancellationToken::new(),
        }
    }

    /// Whether a turn holds this session, running or delivering its ending.
    pub async fn is_held(&self) -> bool {
        !matches!(*self.slot.lock().await, Slot::Available(_))
    }

    /// The turn holding this session, running or delivering its ending.
    pub async fn held_turn(&self) -> Option<Uuid> {
        match &*self.slot.lock().await {
            Slot::Running { turn_id, .. } | Slot::Ending { turn_id, .. } => Some(*turn_id),
            Slot::Available(_) => None,
        }
    }

    /// Remember how the session's last turn let it go, keeping the slot
    /// while that ending was a Stop.
    fn record_release(&self, slot: &mut Slot, released: Released) {
        *slot = Slot::Available(Some(released));
        tracing::info!(session_id = %self.id, turn_id = %released.turn_id, drains = released.drains, "turn handed on");
        let mut stopped = self.stopped.lock().expect("stopped sessions poisoned");
        if released.drains {
            stopped.remove(&self.id);
        } else {
            stopped.insert(self.id, self.slot.clone());
        }
    }

    /// Choose and retain the terminal state while the turn holds the session.
    /// An acknowledged Stop wins over the proposed ending. A cancelled token
    /// also stops the turn unless shutdown is recording an interruption.
    /// Further Stops are refused, and a retry uses the same choice.
    pub async fn conclude(&self, turn_id: Uuid, proposed: TurnState) -> TurnState {
        self.choose_ending(turn_id, proposed, None).await
    }

    pub async fn conclude_failure(&self, turn_id: Uuid, reason: &str) -> TurnState {
        self.conclude_with_cause(turn_id, reason, None).await
    }

    pub(super) async fn conclude_with_cause(
        &self,
        turn_id: Uuid,
        reason: &str,
        provider_failure: Option<ProviderFailure>,
    ) -> TurnState {
        self.choose_ending(
            turn_id,
            TurnState::Failed,
            Some(TurnFailure {
                reason: reason.into(),
                inbound_veto: false,
                provider_failure,
            }),
        )
        .await
    }

    pub async fn conclude_veto(&self, turn_id: Uuid, reason: &str) -> TurnState {
        self.choose_ending(
            turn_id,
            TurnState::Failed,
            Some(TurnFailure {
                reason: reason.into(),
                inbound_veto: true,
                provider_failure: None,
            }),
        )
        .await
    }

    pub(super) async fn failure(&self, turn_id: Uuid) -> Option<TurnFailure> {
        match &*self.slot.lock().await {
            Slot::Ending {
                turn_id: ending,
                failure,
                ..
            } if *ending == turn_id => failure.clone(),
            _ => None,
        }
    }

    async fn choose_ending(
        &self,
        turn_id: Uuid,
        proposed: TurnState,
        failure: Option<TurnFailure>,
    ) -> TurnState {
        let mut slot = self.slot.lock().await;
        match &*slot {
            Slot::Running {
                turn_id: running,
                token,
                stopped,
                stop_requested,
                interrupted_for_message,
                stopped_at,
                arrived_after_stop,
                ..
            } if *running == turn_id => {
                let cancelled = token.is_cancelled() && proposed != TurnState::Interrupted;
                let state = if stop_requested.is_some() || stopped.is_cancelled() || cancelled {
                    TurnState::Cancelled
                } else {
                    proposed
                };
                *slot = Slot::Ending {
                    interrupted_for_message: *interrupted_for_message,
                    turn_id,
                    token: token.clone(),
                    state: state.clone(),
                    failure,
                    queue_held: false,
                    stopped_at: (*stopped_at)
                        .or_else(|| (state == TurnState::Cancelled).then(chrono::Utc::now)),
                    arrived_after_stop: *arrived_after_stop,
                };
                state
            }
            Slot::Ending {
                turn_id: ending,
                state,
                ..
            } if *ending == turn_id => state.clone(),
            _ => proposed,
        }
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

    pub fn start(self, turn_id: Uuid, token: CancellationToken) -> OwnedTurn {
        let withdrawal = token.child_token();
        self.start_delegated(turn_id, token, withdrawal, CancellationToken::new())
    }

    /// Start a turn delegated by another, which `stopped` tells of a Stop.
    pub fn start_delegated(
        mut self,
        turn_id: Uuid,
        token: CancellationToken,
        withdrawal: CancellationToken,
        stopped: CancellationToken,
    ) -> OwnedTurn {
        self.session
            .stopped
            .lock()
            .expect("stopped sessions poisoned")
            .remove(&self.session.id);
        tracing::info!(session_id = %self.session.id, %turn_id, "turn started");
        *self.slot = Slot::Running {
            turn_id,
            token: token.clone(),
            withdrawal: withdrawal.clone(),
            stopped,
            stop_requested: None,
            interrupted_for_message: false,
            stopped_at: None,
            arrived_after_stop: false,
        };
        OwnedTurn {
            session: self.session,
            turn_id,
            token,
            withdrawal,
            released: false,
            settlement: None,
        }
    }
}

/// Unique authority to settle the claimed turn. Its token is shared with
/// execution and shutdown, while only a Stop sets stop_requested.
/// An owner dropped without releasing — its task panicked or was dropped —
/// frees the session without draining its queue.
pub(crate) struct OwnedTurn {
    session: SessionTurns,
    turn_id: Uuid,
    token: CancellationToken,
    withdrawal: CancellationToken,
    released: bool,
    settlement: Option<tokio::sync::oneshot::Sender<Option<swage_storage::Turn>>>,
}

impl OwnedTurn {
    /// Let the queue wait for hand-off if it has accounting or delivery to do.
    pub(crate) fn observe_settlement(
        &mut self,
    ) -> tokio::sync::oneshot::Receiver<Option<swage_storage::Turn>> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        self.settlement = Some(sender);
        receiver
    }

    pub(super) fn take_settlement(
        &mut self,
    ) -> Option<tokio::sync::oneshot::Sender<Option<swage_storage::Turn>>> {
        self.settlement.take()
    }

    pub fn id(&self) -> Uuid {
        self.turn_id
    }

    pub fn session_id(&self) -> Uuid {
        self.session.id
    }

    pub fn cancellation(&self) -> &CancellationToken {
        &self.token
    }

    /// Withdraws the turn's provider calls: cancelled with the turn, and by
    /// a person's Stop before it records what the turn was waiting on.
    pub fn provider_withdrawal(&self) -> &CancellationToken {
        &self.withdrawal
    }

    /// See `SessionTurns::conclude`.
    pub async fn conclude(&self, proposed: TurnState) -> TurnState {
        self.session.conclude(self.turn_id, proposed).await
    }

    /// Free the session once the ending `recorded` has reached its views.
    /// A new submission can claim it at once, even while this turn is still
    /// observing `turn_end`; the returned permission drains the queue only
    /// if nothing has claimed the session since.
    pub async fn release(mut self, recorded: TurnState) -> Option<DrainPermission> {
        let mut slot = self.session.slot.lock().await;
        self.released = true;
        let (for_message, held, stopped_at, arrived_after_stop) = match &*slot {
            Slot::Ending {
                interrupted_for_message,
                queue_held,
                stopped_at,
                arrived_after_stop,
                ..
            } => (
                *interrupted_for_message,
                *queue_held,
                *stopped_at,
                *arrived_after_stop,
            ),
            Slot::Running {
                interrupted_for_message,
                stopped_at,
                arrived_after_stop,
                ..
            } => (
                *interrupted_for_message,
                false,
                *stopped_at,
                *arrived_after_stop,
            ),
            Slot::Available(_) => (false, false, None, false),
        };
        let drains = recorded != TurnState::Interrupted
            && (arrived_after_stop
                || (!held && (for_message || crate::turn_queue::drains_queue_after(recorded))));
        self.session.record_release(
            &mut slot,
            Released {
                turn_id: self.turn_id,
                drains,
                stopped_at,
            },
        );
        drains.then(|| DrainPermission {
            session: self.session.clone(),
            turn_id: self.turn_id,
        })
    }
}

impl Drop for OwnedTurn {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let turn_id = self.turn_id;
        let free = move |session: &SessionTurns, slot: &mut Slot| {
            if let Slot::Running {
                turn_id: held,
                stopped_at,
                ..
            }
            | Slot::Ending {
                turn_id: held,
                stopped_at,
                ..
            } = slot
                && *held == turn_id
            {
                let stopped_at = *stopped_at;
                session.record_release(
                    slot,
                    Released {
                        turn_id,
                        drains: false,
                        stopped_at,
                    },
                );
            }
        };
        if let Ok(mut slot) = self.session.slot.try_lock() {
            free(&self.session, &mut slot);
        } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let session = self.session.clone();
            use tracing::instrument::WithSubscriber;
            std::mem::drop(
                runtime.spawn(
                    async move { free(&session, &mut *session.slot.lock().await) }
                        .with_current_subscriber(),
                ),
            );
        }
    }
}

#[cfg(any(test, feature = "test-fixtures"))]
impl crate::state::AppState {
    /// Hold the session as a running turn would, with `token` as the one
    /// Stop and shutdown cancel, until `vacate_session`.
    pub async fn occupy_session(&self, session_id: Uuid, token: CancellationToken) {
        let owner = self
            .turn_ownership
            .session(session_id)
            .claim()
            .await
            .expect("the session to occupy is free")
            .start(Uuid::new_v4(), token);
        self.turn_ownership
            .occupied
            .lock()
            .await
            .insert(session_id, owner);
    }

    /// Free a session `occupy_session` held, without draining its queue.
    pub async fn vacate_session(&self, session_id: Uuid) {
        let owner = self
            .turn_ownership
            .occupied
            .lock()
            .await
            .remove(&session_id);
        if let Some(owner) = owner {
            let _ = owner.release(TurnState::Cancelled).await;
        }
    }

    /// Whether a turn holds the session.
    pub async fn session_is_occupied(&self, session_id: Uuid) -> bool {
        self.turn_ownership.session(session_id).is_held().await
    }

    /// Every session a turn holds.
    pub async fn occupied_sessions(&self) -> std::collections::HashSet<Uuid> {
        self.turn_ownership.held_sessions().await
    }

    /// The cancellation token of the turn holding the session.
    pub async fn session_turn_token(&self, session_id: Uuid) -> Option<CancellationToken> {
        self.turn_ownership
            .held()
            .await
            .into_iter()
            .find(|held| held.session_id == session_id)
            .map(|held| held.token)
    }
}

/// Single-use authority to claim a successor after this particular ending.
pub(crate) struct DrainPermission {
    session: SessionTurns,
    turn_id: Uuid,
}

impl DrainPermission {
    pub fn session_id(&self) -> Uuid {
        self.session.id
    }

    /// Keep the comparison and the durable drain inside one claim. A newer
    /// owner invalidates this permission even after that owner has left, and
    /// so does a Stop of the conversation since.
    pub async fn claim(self) -> Option<TurnClaim> {
        let slot = self.session.slot.clone().lock_owned().await;
        matches!(*slot, Slot::Available(Some(released)) if released.turn_id == self.turn_id && released.drains)
            .then_some(TurnClaim {
                session: self.session,
                slot,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::make_state_with_session;
    use crate::turn::{TurnInput, cancel_turn, claim_person_turn};
    use swage_protocol::client::{turn::MessageAttachment, websocket::ServerEvent};
    use swage_storage::{MessageOrigin, NewQueuedTurnInput};

    #[tokio::test]
    async fn the_journal_links_start_stop_and_release_by_session_and_turn() {
        let trace = swage_agent::fixtures::TraceRecorder::default();
        let session_id = Uuid::new_v4();
        let turn_id = Uuid::new_v4();
        trace
            .capture(async {
                let session = TurnOwnership::default().session(session_id);
                let owner = session
                    .claim()
                    .await
                    .unwrap()
                    .start(turn_id, CancellationToken::new());
                session
                    .stop(crate::turn::STOPPED_BY_PERSON.into(), async |_| {})
                    .await
                    .unwrap();
                assert!(owner.release(TurnState::Cancelled).await.is_none());
            })
            .await;
        let events = trace.messages();
        let messages: Vec<_> = events
            .iter()
            .filter(|event| *event.metadata.level() == tracing::Level::INFO)
            .filter(|event| {
                event.fields.get("session_id") == Some(&session_id.to_string())
                    && event.fields.get("turn_id") == Some(&turn_id.to_string())
            })
            .filter_map(|event| event.message())
            .collect();
        assert_eq!(
            messages,
            ["turn started", "turn stop accepted", "turn handed on"]
        );
    }

    #[tokio::test]
    async fn dropping_an_owner_logs_the_actual_release_once_even_when_the_slot_is_busy() {
        for busy in [false, true] {
            let trace = swage_agent::fixtures::TraceRecorder::default();
            let session_id = Uuid::new_v4();
            let turn_id = Uuid::new_v4();
            trace
                .capture(async {
                    let session = TurnOwnership::default().session(session_id);
                    let owner = session
                        .claim()
                        .await
                        .unwrap()
                        .start(turn_id, CancellationToken::new());
                    let guard = if busy {
                        Some(session.slot.lock().await)
                    } else {
                        None
                    };
                    drop(owner);
                    if busy {
                        assert!(
                            !trace
                                .messages()
                                .iter()
                                .any(|event| event.message() == Some("turn handed on"))
                        );
                    }
                    drop(guard);
                    tokio::time::timeout(std::time::Duration::from_secs(5), async {
                        while session.is_held().await {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .expect("the dropped owner frees its slot");
                })
                .await;
            let events = trace.messages();
            let mut releases = events
                .iter()
                .filter(|event| event.message() == Some("turn handed on"));
            let release = releases.next().expect("the release is recorded");
            assert_eq!(*release.metadata.level(), tracing::Level::INFO);
            assert_eq!(release.fields["turn_id"], turn_id.to_string());
            assert_eq!(release.fields["session_id"], session_id.to_string());
            assert_eq!(release.fields["drains"], "false");
            assert!(releases.next().is_none());
        }
    }

    /// A Stop records its questions while the turn still runs, so the
    /// turn's own cancellation finds them decided and leaves their reason;
    /// the turn's provider calls are withdrawn before that record is made,
    /// so none leaves while it is written.
    #[tokio::test]
    async fn stop_records_questions_before_signalling_execution() {
        let ownership = TurnOwnership::default();
        let session = ownership.session(Uuid::new_v4());
        let turn_id = Uuid::new_v4();
        let token = CancellationToken::new();
        let owner = session.claim().await.unwrap().start(turn_id, token.clone());
        let withdrawal = owner.provider_withdrawal().clone();
        assert!(!withdrawal.is_cancelled());
        assert_eq!(
            session
                .stop(crate::turn::STOPPED_BY_PERSON.into(), async |id| {
                    assert_eq!(id, turn_id);
                    assert!(withdrawal.is_cancelled(), "withdrawn before the record");
                    assert!(!token.is_cancelled());
                })
                .await,
            Some(turn_id)
        );
        assert!(token.is_cancelled());
        assert_eq!(
            owner.conclude(TurnState::Completed).await,
            TurnState::Cancelled
        );
    }

    #[tokio::test]
    async fn a_completed_owner_cannot_drain_past_a_stop_during_admission() {
        let (state, session_id) = make_state_with_session(vec![]).await;
        let submit = |text| {
            let state = &state;
            async move { claim_person_turn(state, session_id, None, &TurnInput::text(text)).await }
        };
        let (first, owner) = submit("first").await.unwrap();
        let ending = owner.conclude(TurnState::Completed).await;
        state
            .storage
            .update_turn_state(first.id, ending.clone())
            .await
            .unwrap();
        // Until the ending has reached the views, the session is still held.
        assert!(matches!(
            submit("while delivering").await,
            Err(crate::turn::PersonTurnRefusal::Held { turn_id }) if turn_id == first.id
        ));
        let delayed_drain = owner.release(ending).await.unwrap();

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
                own_turn: false,
                session_id,
                thread_id: second.thread_id,
                origin: MessageOrigin::User,
                content: "leave queued".into(),
                client_id: None,
                requested_model: None,
                turn_options: None,
                skill_names: Vec::new(),
                attachments: vec![],
                attended: true,
                delivery_targets: vec![],
                channel_message_ids: vec![],
                schedule_run_id: None,
                limits_handed_on: None,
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
        let ending = owner.conclude(TurnState::Failed).await;
        let event = match ending {
            TurnState::Cancelled => ServerEvent::Cancelled { turn_id: second.id },
            TurnState::Failed => {
                let (code, message) = crate::websocket::classify_gateway_error(&refusal);
                ServerEvent::TurnFailed {
                    provider_failure: None,
                    turn_id: second.id,
                    code,
                    message,
                }
            }
            ref other => panic!("unexpected admission outcome {other}"),
        };
        state
            .storage
            .update_turn_state(second.id, ending.clone())
            .await
            .unwrap();
        state.send_to_session(session_id, &event).await;
        let permission = owner.release(ending).await;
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

    #[tokio::test]
    async fn input_that_found_a_turn_waits_after_a_stop_and_drains_after_an_ending() {
        let (state, session_id) = make_state_with_session(vec![]).await;
        let session = state.turn_ownership.session(session_id);
        assert!(
            session.claim_arrival(None).await.is_some(),
            "a fresh session drains"
        );

        let stopped = session
            .claim()
            .await
            .unwrap()
            .start(Uuid::new_v4(), CancellationToken::new());
        assert!(
            session.claim_arrival(None).await.is_none(),
            "a held session waits"
        );
        assert!(session.claim_arrival(Some(stopped.id())).await.is_none());
        let holder = stopped.id();
        assert!(stopped.release(TurnState::Cancelled).await.is_none());
        assert!(
            session.claim_arrival(Some(holder)).await.is_none(),
            "input queued behind the stopped turn stands with the queue"
        );
        assert!(
            session.claim_arrival(None).await.is_some(),
            "input that found the session free takes the queue on"
        );

        let completed = session
            .claim()
            .await
            .unwrap()
            .start(Uuid::new_v4(), CancellationToken::new());
        let holder = completed.id();
        assert!(completed.release(TurnState::Completed).await.is_some());
        assert!(
            session.claim_arrival(Some(holder)).await.is_some(),
            "input queued behind a turn that ended drains"
        );
    }
}

#[cfg(test)]
mod occupied_session_tests;
